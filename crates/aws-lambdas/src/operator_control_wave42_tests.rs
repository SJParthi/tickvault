#![cfg(test)]

use super::*;
use chrono::TimeZone;

#[test]
fn test_is_data_destructive_locked_with_muhurat_boundaries() {
    let ist = |y: i32, mo: u32, d: u32, h: u32, mi: u32| -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, mo, d, h, mi, 0).single().unwrap()
            - TimeDelta::seconds(IST_OFFSET_SECS)
    };
    let evening_cfg = "2026-11-08@18:00-19:00";
    assert!(is_data_destructive_locked_with_muhurat(
        ist(2026, 11, 8, 10, 0),
        ""
    ));
    assert!(!is_data_destructive_locked(ist(2026, 11, 8, 18, 30)));
    assert!(is_data_destructive_locked_with_muhurat(
        ist(2026, 11, 8, 18, 30),
        evening_cfg
    ));
    assert!(is_data_destructive_locked_with_muhurat(
        ist(2026, 11, 8, 18, 30),
        "2026-11-08@-"
    ));
    assert!(is_data_destructive_locked_with_muhurat(
        ist(2026, 11, 9, 0, 15),
        "2026-11-08@22:30-23:30"
    ));
    assert!(!is_data_destructive_locked_with_muhurat(
        ist(2026, 11, 9, 18, 30),
        evening_cfg
    ));
}

#[tokio::test]
async fn test_wave42_operator_control_muhurat_lock_and_pagination() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let ist = |y: i32, mo: u32, d: u32, h: u32, mi: u32| -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, mo, d, h, mi, 0).single().unwrap()
            - TimeDelta::seconds(IST_OFFSET_SECS)
    };

    // 1. Muhurat-aware data-destructive lock.
    let evening_cfg = "2026-11-08@18:00-19:00";
    assert!(is_data_destructive_locked_with_muhurat(
        ist(2026, 11, 8, 10, 0),
        ""
    ));
    assert!(!is_data_destructive_locked(ist(2026, 11, 8, 18, 30)));
    assert!(is_data_destructive_locked_with_muhurat(
        ist(2026, 11, 8, 18, 30),
        evening_cfg
    ));
    // Unset Muhurat date still locks the whole Muhurat date fail-closed.
    assert!(is_data_destructive_locked_with_muhurat(
        ist(2026, 11, 8, 18, 30),
        "2026-11-08@-"
    ));
    // Late Muhurat window crossing IST midnight locks into the +60m tail.
    assert!(is_data_destructive_locked_with_muhurat(
        ist(2026, 11, 9, 0, 15),
        "2026-11-08@22:30-23:30"
    ));
    // Normal evening on a non-Muhurat date remains unlocked.
    assert!(!is_data_destructive_locked_with_muhurat(
        ist(2026, 11, 9, 18, 30),
        evening_cfg
    ));

    // 2. docker-reset off-hours requires force=true parity (409, zero SSM calls).
    let (status, body) = super::tests::docker_reset_off_hours_no_force().await;
    assert_eq!(status, 409);
    assert!(body["error"].as_str().unwrap_or("").contains("force"));

    // 3. Both operator_control and qdb_console_proxy SQL gates block files(...),
    // parquet_metadata, double-quote desync, control chars, NBSP files(...),
    // tagged dollar-quotes, quoted core DML/DDL, and unclosed quotes while
    // allowing quoted operational values like 'resume' and '$100'.
    for blocked in [
        "SELECT * FROM files('/')",
        "SELECT * FROM FILES ('/etc/passwd')",
        "SELECT * FROM files\x0b('/')",
        "SELECT * FROM files\u{00a0}('/')",
        "SELECT\x0b1",
        "\x0bSELECT 1",
        "SELECT * FROM parquet_metadata('x')",
        r#"SELECT 1 AS "'", flush_query_cache(), 1 AS "'""#,
        r#"SELECT * FROM "files"('/')"#,
        r#"SELECT 1 AS "unclosed"#,
        "SELECT $a$'$a$, flush_query_cache(), $a$'$a$",
        "SELECT $tag$'x'$tag$",
        "SELECT 'drop' FROM ticks",
        "ALTER TABLE ticks RESUME WAL",
        "SELECT * FROM market_halt_events WHERE action = 'resume",
    ] {
        assert!(!is_safe_sql(blocked), "opctl must block: {blocked:?}");
        assert!(
            !crate::qdb_console_proxy::is_safe_sql(blocked),
            "qdb proxy must block: {blocked:?}"
        );
    }
    for allowed in [
        "SELECT * FROM market_halt_events WHERE action = 'resume'",
        r#"SELECT * FROM market_halt_events WHERE "action" = 'resume'"#,
        "SELECT files_count FROM stats LIMIT 5",
        "SELECT\t'$100'\nFROM stats",
    ] {
        assert!(is_safe_sql(allowed), "opctl must allow: {allowed:?}");
        assert!(
            crate::qdb_console_proxy::is_safe_sql(allowed),
            "qdb proxy must allow: {allowed:?}"
        );
    }

    // 3b. AwsShell param_cache helper skips empty values and caps at MAX_PARAM_CACHE_ENTRIES (64).
    let mut pcache: std::collections::HashMap<String, (String, std::time::Instant)> =
        std::collections::HashMap::new();
    let t0 = std::time::Instant::now();
    store_cached_param(&mut pcache, "/empty/err", "", t0);
    assert!(
        pcache.is_empty(),
        "empty SSM error value must never be cached"
    );
    for i in 0..(MAX_PARAM_CACHE_ENTRIES + 16) {
        store_cached_param(&mut pcache, &format!("/p/{i}"), &format!("v{i}"), t0);
    }
    assert_eq!(pcache.len(), MAX_PARAM_CACHE_ENTRIES);
    // Empty overwrite removes an existing stale key rather than caching "".
    store_cached_param(
        &mut pcache,
        &format!("/p/{}", MAX_PARAM_CACHE_ENTRIES + 15),
        "",
        t0,
    );
    assert_eq!(pcache.len(), MAX_PARAM_CACHE_ENTRIES - 1);

    // 4. CloudWatch firing_alarms_from_client paginates NextToken, collects
    // both MetricAlarms and CompositeAlarms, and caps at MAX_ALARM_PAGES (10).
    let cbor_text = |text: &str| -> Vec<u8> {
        let mut out = vec![0x60 | u8::try_from(text.len()).unwrap()];
        out.extend_from_slice(text.as_bytes());
        out
    };
    let mut page1 = vec![0xA2];
    page1.extend(cbor_text("MetricAlarms"));
    page1.push(0x81);
    page1.push(0xA1);
    page1.extend(cbor_text("AlarmName"));
    page1.extend(cbor_text("metric-a1"));
    page1.extend(cbor_text("NextToken"));
    page1.extend(cbor_text("tok2"));

    let mut page2 = vec![0xA1];
    page2.extend(cbor_text("CompositeAlarms"));
    page2.push(0x81);
    page2.push(0xA1);
    page2.extend(cbor_text("AlarmName"));
    page2.extend(cbor_text("comp-a2"));

    let calls = Arc::new(AtomicUsize::new(0));
    let calls_cb = Arc::clone(&calls);
    let (ep, reqs) = crate::test_support::start_loopback_aws(move |_| {
        let n = calls_cb.fetch_add(1, Ordering::SeqCst);
        crate::test_support::LoopbackResponse {
            status: 200,
            content_type: "application/cbor",
            body: if n == 0 { page1.clone() } else { page2.clone() },
        }
    })
    .await;
    let cw = crate::clients::cloudwatch(&crate::test_support::loopback_sdk_config(&ep).await);
    let (names, truncated) = firing_alarms_from_client(&cw)
        .await
        .expect("firing_alarms_from_client succeeds");
    assert_eq!(names, vec!["metric-a1".to_string(), "comp-a2".to_string()]);
    assert!(!truncated);
    assert_eq!(crate::test_support::recorded(&reqs).len(), 2);

    // Page-cap check at MAX_ALARM_PAGES (10).
    let mut endless = vec![0xA2];
    endless.extend(cbor_text("CompositeAlarms"));
    endless.push(0x81);
    endless.push(0xA1);
    endless.extend(cbor_text("AlarmName"));
    endless.extend(cbor_text("comp-loop"));
    endless.extend(cbor_text("NextToken"));
    endless.extend(cbor_text("again"));
    let (ep_cap, reqs_cap) =
        crate::test_support::start_loopback_aws(move |_| crate::test_support::LoopbackResponse {
            status: 200,
            content_type: "application/cbor",
            body: endless.clone(),
        })
        .await;
    let cw_cap =
        crate::clients::cloudwatch(&crate::test_support::loopback_sdk_config(&ep_cap).await);
    let (capped, is_trunc) = firing_alarms_from_client(&cw_cap)
        .await
        .expect("capped firing_alarms_from_client succeeds");
    assert_eq!(MAX_ALARM_PAGES, 10);
    assert_eq!(capped.len(), MAX_ALARM_PAGES);
    assert!(is_trunc);
    assert_eq!(
        crate::test_support::recorded(&reqs_cap).len(),
        MAX_ALARM_PAGES
    );

    // 5. qdb_console_proxy::ReqwestUpstream::new() reuses OnceLock-cached client.
    tokio::task::spawn_blocking(|| {
        let _first = crate::qdb_console_proxy::ReqwestUpstream::new()
            .expect("first ReqwestUpstream::new succeeds");
        let _second = crate::qdb_console_proxy::ReqwestUpstream::new()
            .expect("second ReqwestUpstream::new reuses OnceLock client");
    })
    .await
    .expect("blocking task finishes");
}
