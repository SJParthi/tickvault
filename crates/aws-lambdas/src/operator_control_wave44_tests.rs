#![cfg(test)]

use serde_json::json;

use super::tests::{AUTH_SECRET, MockShell, body_of, post, status_of};
use super::wave43_helpers::scrub_command_output;
use super::*;

#[test]
fn test_parse_sql_csv_keeps_quoted_commas_quotes_and_newlines() {
    for (text, expected) in [
        ("event,detail\nfilled,\"ACME, LTD\"\n", "ACME, LTD"),
        ("event,detail\nfilled,\"said \"\"ok\"\"\"\n", "said \"ok\""),
        (
            "event,detail\r\nfilled,\"line 1\nline 2\"\r\n",
            "line 1\nline 2",
        ),
        (
            "event,detail\r\nfilled,\"line 1\r\nline 2\"\r\n",
            "line 1\r\nline 2",
        ),
        ("\u{feff}event,detail\nfilled,\"₹ café\"\n", "₹ café"),
        ("event,detail\nfilled,", ""),
        ("event,detail\nfilled,\"\"", ""),
    ] {
        let data = parse_sql_csv(text).unwrap();
        assert_eq!(data.columns, ["event", "detail"]);
        assert_eq!(data.rows.len(), 1);
        assert_eq!(data.rows[0], ["filled", expected]);
    }
}

#[test]
fn test_sql_csv_syntax_valid_refuses_ambiguous_quotes() {
    for text in [
        "event,detail\nfilled,\"cut",
        "event,detail\nfilled,bad\"quote",
        "event,detail\nfilled,\"ok\"extra",
    ] {
        assert!(!sql_csv_syntax_valid(text));
        assert_eq!(parse_sql_csv(text), Err(SqlQueryError::InvalidCsv));
    }
    assert!(sql_csv_syntax_valid(
        "event,detail\nfilled,\"said \"\"ok\"\"\"\n"
    ));
}

#[test]
fn test_parse_sql_csv_distinguishes_header_only_missing_and_wrong_width() {
    assert_eq!(
        parse_sql_csv("event,detail\r\n").unwrap(),
        SqlQueryData {
            columns: vec!["event".to_string(), "detail".to_string()],
            rows: Vec::new(),
        }
    );
    for text in [
        "",
        "\r\n",
        "event,detail\nfilled\n",
        "event,detail\nfilled,ok,extra\n",
    ] {
        assert_eq!(parse_sql_csv(text), Err(SqlQueryError::InvalidCsv));
    }
}

#[test]
fn test_parse_sql_csv_keeps_row_and_byte_bounds() {
    let at_limit = format!("value\n{}", "x\n".repeat(1000));
    assert_eq!(parse_sql_csv(&at_limit).unwrap().rows.len(), 1000);
    assert_eq!(
        parse_sql_csv(&format!("{at_limit}x\n")),
        Err(SqlQueryError::TooLarge)
    );
    assert_eq!(
        parse_sql_csv(&"x".repeat(SQL_MAX_BYTES + 1)),
        Err(SqlQueryError::TooLarge)
    );
}

#[tokio::test]
async fn test_sql_route_returns_structured_cells_and_original_download() {
    let csv = "event,detail\r\nfilled,\"comma, quote \"\"ok\"\" and\nnewline\"\r\n";
    let shell = MockShell::with_invocation(Ok((
        "Success".to_string(),
        format!("{csv}{SQL_HTTP_OK}{SQL_COMPLETE}"),
        String::new(),
    )));
    let response = post(
        &shell,
        json!({"action": "sql", "query": "SELECT * FROM order_audit LIMIT 1"}),
    )
    .await;
    assert_eq!(status_of(&response), 200);
    let body = body_of(&response);
    assert_eq!(body["columns"], json!(["event", "detail"]));
    assert_eq!(
        body["rows"],
        json!([["filled", "comma, quote \"ok\" and\nnewline"]])
    );
    assert_eq!(body["csv"], csv);
}

#[tokio::test]
async fn test_sql_route_refuses_malformed_completed_csv() {
    let shell = MockShell::with_invocation(Ok((
        "Success".to_string(),
        format!("a,b\n1\n{SQL_HTTP_OK}{SQL_COMPLETE}"),
        String::new(),
    )));
    let response = post(&shell, json!({"action": "sql", "query": "SELECT 1"})).await;
    assert_eq!(status_of(&response), 502);
    assert_eq!(body_of(&response)["ok"], false);
    assert!(body_of(&response).get("rows").is_none());
}

#[test]
fn test_parse_sql_csv_never_drops_ambiguous_blank_records() {
    for text in ["value\n\n", "value\r\n\r\n", "value\r\r", "\nvalue\n"] {
        assert_eq!(parse_sql_csv(text), Err(SqlQueryError::InvalidCsv));
    }
    let empty = parse_sql_csv("value\r\n\"\"\r\n").unwrap();
    assert_eq!(empty.rows, vec![vec![String::new()]]);
    assert!(parse_sql_csv("value\r\n").unwrap().rows.is_empty());
    assert_eq!(
        parse_sql_csv("value\r\n\"line 1\r\n\r\nline 2\"\r\n")
            .unwrap()
            .rows[0][0],
        "line 1\r\n\r\nline 2"
    );
}

#[test]
fn test_completed_sql_csv_requires_exact_http_200_without_leaking_body() {
    for status in [
        "201", "204", "206", "301", "302", "307", "308", "400", "500",
    ] {
        let response = format!("private upstream body\nTV_SQL_HTTP_{status}\n{SQL_COMPLETE}");
        assert_eq!(
            completed_sql_csv(response, ""),
            Err(SqlQueryError::Failed),
            "{status}"
        );
    }
    let csv = "value\n1\n";
    assert_eq!(
        completed_sql_csv(format!("{csv}{SQL_HTTP_OK}{SQL_COMPLETE}"), ""),
        Ok(csv.to_string())
    );
}

#[test]
fn test_completed_sql_csv_preserves_embedded_markers_and_refuses_forged_boundary() {
    let csv = format!("value\n\"{SQL_HTTP_OK}{SQL_COMPLETE}\"\n");
    assert_eq!(
        completed_sql_csv(format!("{csv}{SQL_HTTP_OK}{SQL_COMPLETE}"), ""),
        Ok(csv)
    );
    // The capped stream can coincidentally end with an in-body HTTP200
    // marker, but its body portion is then MAX+1 and cannot be accepted.
    let captured = format!("{}{SQL_HTTP_OK}", "x".repeat(SQL_MAX_BYTES + 1));
    assert_eq!(captured.len(), SQL_MAX_BYTES + SQL_HTTP_OK.len() + 1);
    assert_eq!(
        completed_sql_csv(format!("{captured}{SQL_COMPLETE}"), ""),
        Err(SqlQueryError::TooLarge)
    );
}

#[tokio::test]
async fn test_sql_route_refuses_redirect_with_csv_shaped_body() {
    let shell = MockShell::with_invocation(Ok((
        "Success".to_string(),
        format!("private_header\nprivate_row\nTV_SQL_HTTP_302\n{SQL_COMPLETE}"),
        String::new(),
    )));
    let response = post(&shell, json!({"action": "sql", "query": "SELECT 1"})).await;
    assert_eq!(status_of(&response), 502);
    let body = body_of(&response);
    assert_eq!(body["ok"], false);
    assert!(body.get("csv").is_none());
    assert!(body.get("rows").is_none());
    assert!(!body.to_string().contains("private_"));
}

#[test]
fn test_auth_failure_guard_fifo_expiry_staggered_restart_and_bounded_queue() {
    let g = AuthFailureGuard::new();
    // Stagger 100 entries at t=0 and the rest at t=100 to fill the table.
    for i in 0..100 {
        assert_eq!(
            g.record_failure(&format!("early-{i}"), 0),
            AuthFailureRecord::Counted(1)
        );
    }
    for i in 100..AUTH_FAILURE_MAX_SOURCES {
        assert_eq!(
            g.record_failure(&format!("late-{i}"), 100),
            AuthFailureRecord::Counted(1)
        );
    }
    assert_eq!(g.tracked_sources(), AUTH_FAILURE_MAX_SOURCES);

    // All windows are live at t=150: new sources return Untracked in O(1).
    assert_eq!(
        g.record_failure("overflow-a", 150),
        AuthFailureRecord::Untracked { untracked_total: 1 }
    );
    assert_eq!(
        g.record_failure("overflow-b", 150),
        AuthFailureRecord::Untracked { untracked_total: 2 }
    );
    assert_eq!(g.tracked_sources(), AUTH_FAILURE_MAX_SOURCES);

    // Restart early-0 at t=AUTH_FAILURE_WINDOW_SECS so its old queue slot
    // is now stale while its table entry is live until 2*window.
    assert_eq!(
        g.record_failure("early-0", AUTH_FAILURE_WINDOW_SECS),
        AuthFailureRecord::Counted(1)
    );

    // New source at t=AUTH_FAILURE_WINDOW_SECS prunes early-1..early-99
    // (99 expired), preserves restarted early-0, stops at live late-100,
    // and inserts itself.
    assert_eq!(
        g.record_failure("fresh", AUTH_FAILURE_WINDOW_SECS),
        AuthFailureRecord::Counted(1)
    );
    assert_eq!(g.tracked_sources(), AUTH_FAILURE_MAX_SOURCES - 98);
    // early-0 must still be live with count incrementing to 2.
    assert_eq!(
        g.record_failure("early-0", AUTH_FAILURE_WINDOW_SECS + 1),
        AuthFailureRecord::Counted(2)
    );

    // Clock step-back when full evicts stepped-back front entries.
    let g_back = AuthFailureGuard::new();
    for i in 0..AUTH_FAILURE_MAX_SOURCES {
        g_back.record_failure(&format!("t-{i}"), 1_000);
    }
    assert_eq!(
        g_back.record_failure("after-stepback", 500),
        AuthFailureRecord::Counted(1)
    );
    assert_eq!(g_back.tracked_sources(), 1);

    // Repeated failure+success churn behind a live anchor stays bounded.
    let g_churn = AuthFailureGuard::new();
    assert_eq!(
        g_churn.record_failure("anchor", 0),
        AuthFailureRecord::Counted(1)
    );
    for _ in 0..(AUTH_FAILURE_MAX_SOURCES * 3) {
        assert_eq!(
            g_churn.record_failure("flaky", 0),
            AuthFailureRecord::Counted(1)
        );
        g_churn.record_success("flaky");
    }
    assert_eq!(g_churn.tracked_sources(), 1);
    assert!(
        g_churn.state().expiry_queue.len() <= AUTH_FAILURE_MAX_SOURCES * 2,
        "expiry_queue must remain memory-bounded under success/failure churn"
    );
}

/// Wave-30 hostile review fix: a backward clock jump must never leave
/// earlier-expiring sources head-of-line blocked behind a later-expiring
/// source at the front of `expiry_queue`.
#[test]
fn test_auth_failure_guard_min_heap_avoids_head_of_line_blocking_after_backward_clock_step() {
    let g = AuthFailureGuard::new();
    // src_A fails at t=1000 (window_end = 1300).
    assert_eq!(
        g.record_failure("src_A", 1_000),
        AuthFailureRecord::Counted(1)
    );

    // Clock steps back to t=800; 4,095 B_i sources fail (window_end = 1100).
    for i in 0..(AUTH_FAILURE_MAX_SOURCES - 1) {
        assert_eq!(
            g.record_failure(&format!("B_{i}"), 800),
            AuthFailureRecord::Counted(1)
        );
    }
    assert_eq!(g.tracked_sources(), AUTH_FAILURE_MAX_SOURCES);

    // Clock advances to t=1100: all 4,095 B_i are expired while src_A is
    // still live (1000 <= 1100 < 1300). A new source must evict all expired
    // B_i via the min-heap and be tracked instead of returning Untracked.
    assert_eq!(
        g.record_failure("src_new", 1_100),
        AuthFailureRecord::Counted(1)
    );
    assert_eq!(
        g.tracked_sources(),
        2,
        "all 4,095 expired B_i must be evicted, leaving only live src_A and src_new"
    );
    assert_eq!(
        g.record_failure("src_A", 1_100),
        AuthFailureRecord::Counted(2),
        "live src_A must remain tracked"
    );
}

#[test]
fn test_sql_query_command_and_too_large_boundaries() {
    let cmd = sql_query_command("SELECT 1");
    assert!(
        cmd.contains("mktemp"),
        "command must stage body in temp file: {cmd}"
    );
    assert!(
        cmd.contains("trap 'rm -f \"$f\"' EXIT INT TERM"),
        "command must clean up temp file on EXIT, INT, and TERM: {cmd}"
    );
    assert!(cmd.contains(&format!(
        "curl -sS --max-time 5 -o \"$f\" --max-filesize {SQL_MAX_DOWNLOAD_BYTES}"
    )));
    assert!(cmd.contains("wc -c < \"$f\""));
    assert!(cmd.contains(&SQL_MAX_BYTES.to_string()));
    assert!(cmd.contains("TV_SQL_TOO_LARGE"));
    assert!(cmd.contains("TV_SQL_HTTP_200"));
    assert!(cmd.contains("TV_SQL_OK"));
    assert!(cmd.contains("query=SELECT%201&limit=1000"));
    assert!(
        !cmd.contains("head -c") && !cmd.contains("pipefail"),
        "must not pipe into head -c under pipefail (causes SIGPIPE > 64 KiB): {cmd}"
    );

    // Exact cap succeeds.
    assert_eq!(
        completed_sql_csv(
            format!("{}{SQL_HTTP_OK}{SQL_COMPLETE}", "x".repeat(SQL_MAX_BYTES)),
            ""
        )
        .unwrap()
        .len(),
        SQL_MAX_BYTES
    );
    // SQL_MAX_BYTES + 1, SQL_MAX_BYTES + 2, and > 64 KiB all return TooLarge.
    for size in [SQL_MAX_BYTES + 1, SQL_MAX_BYTES + 2, 70_000] {
        assert_eq!(
            completed_sql_csv(
                format!("{}{SQL_HTTP_OK}{SQL_COMPLETE}", "x".repeat(size)),
                ""
            ),
            Err(SqlQueryError::TooLarge),
            "size={size}"
        );
    }
    // On-box TV_SQL_TOO_LARGE sentinel returns TooLarge cleanly.
    assert_eq!(
        completed_sql_csv(format!("{SQL_TOO_LARGE}{SQL_COMPLETE}"), ""),
        Err(SqlQueryError::TooLarge)
    );
    // Embedded TV_SQL_TOO_LARGE inside a valid CSV is preserved, not confused with sentinel.
    let embedded = format!("col\n\"{SQL_TOO_LARGE}\"\n");
    assert_eq!(
        completed_sql_csv(format!("{embedded}{SQL_HTTP_OK}{SQL_COMPLETE}"), ""),
        Ok(embedded)
    );
    // Non-200 status marker emitted without body still maps to Failed.
    assert_eq!(
        completed_sql_csv(format!("\nTV_SQL_HTTP_500\n{SQL_COMPLETE}"), ""),
        Err(SqlQueryError::Failed)
    );
}

#[tokio::test]
async fn test_sql_route_too_large_sentinel_oversized_query_and_body_cap() {
    // 1) On-box TV_SQL_TOO_LARGE sentinel surfaces the dedicated TooLarge message.
    let shell_big = MockShell::with_invocation(Ok((
        "Success".to_string(),
        format!("{SQL_TOO_LARGE}{SQL_COMPLETE}"),
        String::new(),
    )));
    let resp_big = post(&shell_big, json!({"action": "sql", "query": "SELECT 1"})).await;
    assert_eq!(status_of(&resp_big), 502);
    let body_big = body_of(&resp_big);
    assert_eq!(body_big["ok"], false);
    assert!(
        body_big["error"]
            .as_str()
            .is_some_and(|e| e.contains("too large")),
        "expected too-large message, got {body_big}"
    );

    // 2) SQL query exceeding MAX_SQL_LEN is rejected with 400 before SSM/url_quote.
    let shell_forbid = MockShell::forbidding_ssm("oversized query or body must not reach SSM");
    let too_long_sql = format!("SELECT '{}'", "a".repeat(MAX_SQL_LEN));
    assert!(too_long_sql.chars().count() > MAX_SQL_LEN);
    let resp_long = post(
        &shell_forbid,
        json!({"action": "sql", "query": too_long_sql}),
    )
    .await;
    assert_eq!(status_of(&resp_long), 400);
    assert!(
        body_of(&resp_long)["error"]
            .as_str()
            .is_some_and(|e| e.contains("query too long"))
    );

    // 3) Query at exact MAX_SQL_LEN is accepted and reaches SSM.
    let prefix = "SELECT '";
    let suffix = "'";
    let exact_sql = format!(
        "{prefix}{}{suffix}",
        "a".repeat(MAX_SQL_LEN - prefix.len() - suffix.len())
    );
    assert_eq!(exact_sql.chars().count(), MAX_SQL_LEN);
    let shell_ok = MockShell::with_invocation(Ok((
        "Success".to_string(),
        format!("v\n1\n{SQL_HTTP_OK}{SQL_COMPLETE}"),
        String::new(),
    )));
    let resp_exact = post(&shell_ok, json!({"action": "sql", "query": exact_sql})).await;
    assert_eq!(status_of(&resp_exact), 200);

    // 4) Oversized plain string event["body"] rejected with 413 pre-JSON-decode.
    let huge_plain = json!({
        "requestContext": {"http": {"method": "POST"}},
        "headers": {"authorization": format!("Bearer {AUTH_SECRET}")},
        "body": "x".repeat(MAX_REQUEST_BODY_BYTES + 1),
    });
    let resp_plain = route(&huge_plain, &shell_forbid).await;
    assert_eq!(status_of(&resp_plain), 413);
    assert_eq!(body_of(&resp_plain)["error"], "request body too large");

    // 5) Oversized base64 event["body"] rejected with 413 pre-base64-decode.
    use base64::Engine as _;
    let encoded_over =
        base64::engine::general_purpose::STANDARD.encode(vec![b' '; MAX_REQUEST_BODY_BYTES + 1]);
    let huge_b64 = json!({
        "requestContext": {"http": {"method": "POST"}},
        "headers": {"authorization": format!("Bearer {AUTH_SECRET}")},
        "isBase64Encoded": true,
        "body": encoded_over,
    });
    let resp_b64 = route(&huge_b64, &shell_forbid).await;
    assert_eq!(status_of(&resp_b64), 413);
    assert_eq!(body_of(&resp_b64)["error"], "request body too large");
}

#[test]
fn test_non_finite_prometheus_values_rejected_in_avg_ns_and_ws_lag_rows() {
    // avg_ns must reject NaN, +/-Inf operands, and overflowing ratios.
    for (sum_v, count_v) in [
        ("NaN", "1.0"),
        ("1.0", "NaN"),
        ("inf", "inf"),
        ("inf", "1.0"),
        ("-inf", "1.0"),
        ("+Inf", "1.0"),
        ("1.0", "inf"),
        ("1e308", "1e-308"),
        ("100", "-5"),
    ] {
        assert_eq!(
            avg_ns(sum_v, count_v),
            None,
            "avg_ns({sum_v:?}, {count_v:?}) must return None"
        );
    }
    assert_eq!(avg_ns("250.0", "2.0"), Some(125.0));

    // prom_value rejects NaN and +/-Inf samples.
    assert_eq!(prom_value("metric{a=\"1\"} 42.5"), Some(42.5));
    assert_eq!(prom_value("metric{a=\"1\"} NaN"), None);
    assert_eq!(prom_value("metric{a=\"1\"} +Inf"), None);
    assert_eq!(prom_value("metric{a=\"1\"} -Inf"), None);
    assert_eq!(prom_value("metric{a=\"1\"} inf"), None);

    // parse_ws_lag_rows drops le="NaN", le="-Inf", le="garbage", and non-finite
    // sample values without panicking during sort or corrupting quantiles.
    let raw: Vec<String> = [
        r#"tv_dhan_ws_lag_ms_bucket{connection="0",le="NaN"} 100"#,
        r#"tv_dhan_ws_lag_ms_bucket{connection="0",le="-Inf"} 100"#,
        r#"tv_dhan_ws_lag_ms_bucket{connection="0",le="garbage"} 100"#,
        r#"tv_dhan_ws_lag_ms_bucket{connection="0",le="250"} 100"#,
        r#"tv_dhan_ws_lag_ms_bucket{connection="0",le="100"} 60"#,
        r#"tv_dhan_ws_lag_ms_bucket{connection="0",le="+Inf"} 100"#,
        r#"tv_dhan_ws_lag_ms_bucket{connection="0",le="50"} NaN"#,
        r#"tv_dhan_ws_lag_ms_count{connection="0"} 100"#,
        r#"tv_dhan_ws_conn_instruments{connection="0"} +Inf"#,
        // A connection with only non-finite / NaN entries must not emit a row.
        r#"tv_dhan_ws_lag_ms_count{connection="9"} NaN"#,
        r#"tv_dhan_ws_lag_ms_bucket{connection="9",le="NaN"} 10"#,
    ]
    .iter()
    .map(|s| (*s).to_string())
    .collect();

    let rows = parse_ws_lag_rows(&raw);
    assert_eq!(
        rows.len(),
        1,
        "only valid connection 0 should appear: {rows:?}"
    );
    assert_eq!(rows[0]["connection"], "0");
    assert_eq!(rows[0]["p50_ms"], 100.0);
    assert_eq!(rows[0]["p99_ms"], 250.0);
    assert!(rows[0]["instruments"].is_null());
}

#[test]
fn test_cap_sql_rows_with_comprehensive() {
    // LIMIT injection for SELECT and WITH with custom caps.
    assert_eq!(
        cap_sql_rows_with("SELECT * FROM ticks", 25),
        "SELECT * FROM ticks LIMIT 25"
    );
    assert_eq!(
        cap_sql_rows_with("WITH c AS (SELECT 1) SELECT * FROM c", 15),
        "WITH c AS (SELECT 1) SELECT * FROM c LIMIT 15"
    );
    // Non-positive caps clamp to 1.
    assert_eq!(cap_sql_rows_with("SELECT 1", 0), "SELECT 1 LIMIT 1");
    assert_eq!(
        cap_sql_rows_with("SELECT 1 LIMIT 5", -10),
        "SELECT 1 LIMIT 1"
    );

    // Trailing semicolon and whitespace stripping.
    assert_eq!(
        cap_sql_rows_with("  SELECT * FROM ticks ;  ", 10),
        "SELECT * FROM ticks LIMIT 10"
    );
    assert_eq!(
        cap_sql_rows_with("SELECT * FROM ticks LIMIT 50;", 10),
        "SELECT * FROM ticks LIMIT 10"
    );

    // Existing positive LIMIT: below, equal, above, and overflowing i64.
    assert_eq!(
        cap_sql_rows_with("SELECT * FROM t LIMIT 5", 10),
        "SELECT * FROM t LIMIT 5"
    );
    assert_eq!(
        cap_sql_rows_with("SELECT * FROM t LIMIT 10", 10),
        "SELECT * FROM t LIMIT 10"
    );
    assert_eq!(
        cap_sql_rows_with("SELECT * FROM t LIMIT 11", 10),
        "SELECT * FROM t LIMIT 10"
    );
    assert_eq!(
        cap_sql_rows_with("SELECT * FROM t LIMIT 99999999999999999999999", 10),
        "SELECT * FROM t LIMIT 10"
    );

    // Negative tail LIMIT: within cap, at cap, exceeding cap, overflow.
    assert_eq!(
        cap_sql_rows_with("SELECT * FROM t LIMIT -5", 10),
        "SELECT * FROM t LIMIT -5"
    );
    assert_eq!(
        cap_sql_rows_with("SELECT * FROM t LIMIT -10", 10),
        "SELECT * FROM t LIMIT -10"
    );
    assert_eq!(
        cap_sql_rows_with("SELECT * FROM t LIMIT -25", 10),
        "SELECT * FROM t LIMIT -10"
    );
    assert_eq!(
        cap_sql_rows_with("SELECT * FROM t LIMIT -99999999999999999999999", 10),
        "SELECT * FROM t LIMIT -10"
    );

    // Range LIMIT lo, hi: same-sign within/over cap, mixed-sign, overflow.
    assert_eq!(
        cap_sql_rows_with("SELECT * FROM t LIMIT 10, 15", 10),
        "SELECT * FROM t LIMIT 10, 15"
    );
    assert_eq!(
        cap_sql_rows_with("SELECT * FROM t LIMIT 10, 50", 10),
        "SELECT * FROM t LIMIT 10, 20"
    );
    assert_eq!(
        cap_sql_rows_with("SELECT * FROM t LIMIT -20, -15", 10),
        "SELECT * FROM t LIMIT -20, -15"
    );
    assert_eq!(
        cap_sql_rows_with("SELECT * FROM t LIMIT -50, -5", 10),
        "SELECT * FROM t LIMIT -50, -40"
    );
    assert_eq!(
        cap_sql_rows_with("SELECT * FROM t LIMIT 5, -1", 10),
        "SELECT * FROM t LIMIT 10"
    );
    assert_eq!(
        cap_sql_rows_with("SELECT * FROM t LIMIT -5, 10", 10),
        "SELECT * FROM t LIMIT 10"
    );
    assert_eq!(
        cap_sql_rows_with(
            "SELECT * FROM t LIMIT 99999999999999999999, 999999999999999999999",
            10
        ),
        "SELECT * FROM t LIMIT 10"
    );

    // Non-SELECT/WITH statements left untouched (save trailing semicolon).
    assert_eq!(cap_sql_rows_with("SHOW TABLES;", 10), "SHOW TABLES");
    assert_eq!(
        cap_sql_rows_with("EXPLAIN SELECT * FROM ticks", 10),
        "EXPLAIN SELECT * FROM ticks"
    );

    // Subquery inner LIMIT or trailing comment does not suppress outer LIMIT injection.
    assert_eq!(
        cap_sql_rows_with("SELECT * FROM (SELECT 1 LIMIT 5)", 10),
        "SELECT * FROM (SELECT 1 LIMIT 5) LIMIT 10"
    );
    assert_eq!(
        cap_sql_rows_with("SELECT 1 LIMIT 5 -- trailing comment", 10),
        "SELECT 1 LIMIT 5 -- trailing comment LIMIT 10"
    );
}

#[tokio::test]
async fn test_wave31_paginate_firing_alarms_paginates_caps_and_fails_soft() {
    // 1) Multi-page pagination gathers all pages and sets truncated = false.
    let mut seen_tokens: Vec<Option<String>> = Vec::new();
    let mut page = 0usize;
    let (names, truncated) = paginate_firing_alarms(|tok| {
        seen_tokens.push(tok);
        page += 1;
        let p = page;
        async move {
            match p {
                1 => Ok((
                    vec!["a1".to_string(), "a2".to_string()],
                    Some("t2".to_string()),
                )),
                2 => Ok((vec!["a3".to_string()], None)),
                _ => unreachable!("stops when next_token is None"),
            }
        }
    })
    .await
    .expect("pagination succeeds");
    assert_eq!(seen_tokens, vec![None, Some("t2".to_string())]);
    assert_eq!(names, vec!["a1", "a2", "a3"]);
    assert!(!truncated);

    // 2) Hits MAX_ALARM_PAGES = 10 cap and surfaces truncated = true.
    let mut calls = 0usize;
    let (capped, is_truncated) = paginate_firing_alarms(|_| {
        calls += 1;
        let c = calls;
        async move { Ok((vec![format!("alarm-{c}")], Some(format!("next-{c}")))) }
    })
    .await
    .expect("capped pagination succeeds");
    assert_eq!(calls, MAX_ALARM_PAGES);
    assert_eq!(capped.len(), MAX_ALARM_PAGES);
    assert!(is_truncated);

    // 3) Error on page 2 fails soft to None.
    let failed = paginate_firing_alarms(|tok| async move {
        if tok.is_none() {
            Ok((vec!["a1".to_string()], Some("t2".to_string())))
        } else {
            Err("throttled".to_string())
        }
    })
    .await;
    assert!(failed.is_none());
}

#[test]
fn test_http_method_extracts_v2_and_v1_uppercase() {
    assert_eq!(
        http_method(&json!({"requestContext": {"http": {"method": "post"}}})),
        "POST"
    );
    assert_eq!(http_method(&json!({"httpMethod": "get"})), "GET");
    // Fail closed: missing/malformed method defaults to POST (auth required).
    assert_eq!(http_method(&json!({})), "POST");
}

#[test]
fn test_is_safe_sql_allows_select_and_blocks_mutations() {
    assert!(is_safe_sql("SELECT count() FROM ticks"));
    assert!(!is_safe_sql("DELETE FROM ticks"));
    assert!(!is_safe_sql("SELECT 1; DROP TABLE ticks"));
}

#[test]
fn test_mint_qdb_link_token_default_ttl_verifies_within_ttl() {
    let now = 1_700_000_000i64;
    let tok = mint_qdb_link_token_default_ttl("secret-key", now);
    let (exp_s, sig) = tok.split_once('.').expect("dotted token");
    let exp: i64 = exp_s.parse().expect("numeric exp");
    assert_eq!(exp, now + QDB_LINK_TTL_SECS);
    assert_eq!(sig.len(), 64);
}

#[test]
fn test_sum_counts_sums_numeric_values_and_handles_empty() {
    assert_eq!(sum_counts(&["10", " 25 ", "bad", "5"]), "40");
    assert_eq!(sum_counts(&["bad", ""]), "");
}

#[test]
fn test_parse_storage_extracts_key_values() {
    let out = parse_storage("DISK_PCT=42%\nDISK_USED=10G\nDISK_FREE=40G\nDB_SIZE=2G\n");
    assert_eq!(out["disk_pct"], json!("42%"));
    assert_eq!(out["disk_used_gb"], json!("10"));
    assert_eq!(out["disk_free_gb"], json!("40"));
    assert_eq!(out["db_size_gb"], json!("2"));
}

#[test]
fn test_extract_marked_json_parses_between_markers() {
    let (val, err) = extract_marked_json(
        "prefix\nBEGIN_M\n{\"ok\":true}\nEND_M\nsuffix",
        "BEGIN_M",
        "END_M",
    );
    assert_eq!(val["ok"], json!(true));
    assert!(err.is_empty(), "valid JSON must return empty error: {err}");
    let (empty, missing_err) = extract_marked_json("no markers", "BEGIN_M", "END_M");
    assert!(empty.is_null());
    assert_eq!(missing_err, FEED_API_UNREACHABLE);
    let (bad_val, bad_err) = extract_marked_json("BEGIN_M\n{not json}\nEND_M", "BEGIN_M", "END_M");
    assert!(bad_val.is_null());
    assert_eq!(bad_err, "app API returned invalid JSON");
}

#[test]
fn test_main_sha_cache_fresh_and_resolve_main_sha_after_failed_fetch() {
    assert!(main_sha_cache_fresh("abc1234", 10.0));
    assert!(!main_sha_cache_fresh("", 10.0));
    assert!(!main_sha_cache_fresh("abc1234", MAIN_SHA_TTL_SECS + 1.0));
    assert_eq!(
        resolve_main_sha_after_failed_fetch("abc1234", 100.0),
        "abc1234"
    );
    assert_eq!(
        resolve_main_sha_after_failed_fetch("abc1234", MAIN_SHA_MAX_AGE_SECS + 1.0),
        "unknown"
    );
    assert_eq!(resolve_main_sha_after_failed_fetch("", 10.0), "unknown");
}

#[test]
fn test_html_resp_embeds_footer_and_sets_html_content_type() {
    let r = html_resp("<footer>v-test</footer>");
    assert_eq!(r["statusCode"], json!(200));
    assert_eq!(
        r["headers"]["content-type"],
        json!("text/html; charset=utf-8")
    );
    assert!(
        r["body"]
            .as_str()
            .unwrap_or("")
            .contains("<footer>v-test</footer>")
    );
}

#[test]
fn test_wave44_fix4_parse_view_scrubs_multiline_pem_and_extended_secrets() {
    // 1. Multi-line PEM key inside ERRORS_BEGIN..ERRORS_END must be scrubbed as a single block
    //    so middle key material lines and END marker never leak.
    let pem_begin = concat!("-----BEGIN ", "RSA PRIVATE KEY-----");
    let pem_end = concat!("-----END ", "RSA PRIVATE KEY-----");
    let pem_line1 = concat!("MIIEfakeWave44", "MultiLineKeyBody1");
    let pem_line2 = concat!("MIIEfakeWave44", "MultiLineKeyBody2");
    let view_stdout = format!(
        "APP=active\nTICKS_TODAY=10\nDEPTH_TODAY=5\n\
         ERRORS_BEGIN\n\
         benign before pem\n\
         {pem_begin}\n\
         {pem_line1}\n\
         {pem_line2}\n\
         {pem_end}\n\
         benign after pem\n\
         ERRORS_END\n"
    );
    let parsed = parse_view(&view_stdout);
    let errs = parsed["recent_errors"]
        .as_array()
        .expect("recent_errors array");
    let joined = serde_json::to_string(errs).unwrap();
    assert!(joined.contains("benign before pem"), "{joined}");
    assert!(joined.contains("benign after pem"), "{joined}");
    assert!(joined.contains("[REDACTED-PRIVATE-KEY]"), "{joined}");
    for leaked in [pem_line1, pem_line2, pem_end] {
        assert!(
            !joined.contains(leaked),
            "parse_view leaked multi-line PEM fragment {leaked:?}: {joined}"
        );
    }

    // 2. JSON-escaped KV, Basic auth, ?tok=, X-Amz-Signature, qdb_sess, cookie/set-cookie,
    //    %3D percent-encoded params, and camelCase botToken/secretKey/privateKey.
    let fake_basic = concat!("dXNlcjpw", "YXNzMTIzNDU2==");
    let fake_json_esc_tok = concat!("escaped_tok_", "val_wave44");
    let fake_json_esc_pin = concat!("8877", "66");
    let fake_tok_param = concat!("1799999999.", "deadbeef01234567");
    let fake_sig = concat!("ab12cd34ef56", "7890fedcba98");
    let fake_qdb_sess = concat!("1799999999.", "cafebabe99887766");
    let fake_cookie = concat!("sid_fake_cookie_", "val_44");
    let fake_set_cookie = concat!("qdb_sess=", "1799999999.setcookie44");
    let fake_pct_tok = concat!("pct_enc_tok_", "value44");
    let fake_pct_pin = concat!("4455", "66");
    let fake_bot_tok = concat!("camelBotTok", "Value44");
    let fake_sec_key = concat!("camelSecKey", "Value44");
    let fake_priv_key = concat!("camelPrivKey", "Value44");

    let raw = format!(
        "status=healthy stock=42\n\
         Authorization: Basic {fake_basic}\n\
         {{\\\"access_token\\\": \\\"{fake_json_esc_tok}\\\", \\\"pin\\\": \\\"{fake_json_esc_pin}\\\", \\\"ok\\\": true}}\n\
         GET https://console.example/open?tok={fake_tok_param}&view=1\n\
         https://s3.example/obj?X-Amz-Signature={fake_sig}&X-Amz-Expires=60\n\
         Cookie: {fake_cookie}; qdb_sess={fake_qdb_sess}\n\
         Set-Cookie: \"{fake_set_cookie}; HttpOnly; Secure\"\n\
         redirect=https%3A%2F%2Fconsole.example%2Fopen%3Ftok%3D{fake_pct_tok}%26pin%3D{fake_pct_pin}\n\
         {{\"botToken\": \"{fake_bot_tok}\", \"secretKey\": \"{fake_sec_key}\", \"privateKey\": \"{fake_priv_key}\"}}\n"
    );
    let scrubbed = scrub_command_output(&raw);
    assert!(scrubbed.contains("status=healthy stock=42"), "{scrubbed}");
    assert!(scrubbed.contains("Basic [REDACTED]"), "{scrubbed}");
    assert!(scrubbed.contains(r#"\"ok\": true"#), "{scrubbed}");
    assert!(scrubbed.contains("&view=1"), "{scrubbed}");
    assert!(scrubbed.contains("&X-Amz-Expires=60"), "{scrubbed}");
    for leaked in [
        fake_basic,
        fake_json_esc_tok,
        fake_json_esc_pin,
        fake_tok_param,
        fake_sig,
        fake_qdb_sess,
        fake_cookie,
        "setcookie44",
        fake_pct_tok,
        fake_pct_pin,
        fake_bot_tok,
        fake_sec_key,
        fake_priv_key,
    ] {
        assert!(
            !scrubbed.contains(leaked),
            "scrub_command_output leaked {leaked:?}: {scrubbed}"
        );
    }

    // 3. Idempotence and marker-smuggling resistance.
    let scrubbed_twice = scrub_command_output(&scrubbed);
    assert_eq!(scrubbed, scrubbed_twice);
    let smuggled = scrub_command_output("tok=[REDACTED]REAL_SMUGGLED_SECRET&ok=1");
    assert_eq!(smuggled, "tok=[REDACTED]&ok=1");
}

#[test]
fn test_wave45_scrub_command_output_quoted_escaped_multiline_bot_proxy_and_sigv4() {
    let raw = concat!(
        "status=healthy\n",
        "access_token = \"quoted_spaced_45\" api_key='single_45' token: \"colon_45\"\n",
        "{\"outer\":\"{\\\"access_token\\\":\\\"nested_esc_45\\\",\\\"token\\\":\\\"nested_tok_45\\\",\\\"ok\\\":true}\"}\n",
        "Authorization: Bearer line1_tok_45\r\n cont_line2_45\r\nHost: api.dhan.co\n",
        "Proxy-Authorization: Basic cHJveHlfNDVfdGVzdA==\r\n proxy_cont_45\r\nHost: proxy\n",
        "POST https://api.telegram.org/bot123456:SHORT_BOT_45/sendMessage HTTP/1.1\n",
        "Authorization: AWS4-HMAC-SHA256 Credential=AKIAWAVE45KEY/20261227/ap-south-1/s3/aws4_request,\r\n ",
        "SignedHeaders=host, Signature=deadbeef45001122\r\nHost: s3.amazonaws.com\n"
    );
    let scrubbed = scrub_command_output(raw);
    assert!(scrubbed.contains("status=healthy"), "{scrubbed}");
    assert!(scrubbed.contains(r#"\"ok\":true"#), "{scrubbed}");
    assert!(scrubbed.contains("Host: api.dhan.co"), "{scrubbed}");
    assert!(scrubbed.contains("Host: proxy"), "{scrubbed}");
    assert!(scrubbed.contains("Host: s3.amazonaws.com"), "{scrubbed}");
    assert!(
        scrubbed.contains("https://api.telegram.org/[REDACTED-BOT]/sendMessage"),
        "{scrubbed}"
    );
    assert!(
        scrubbed.contains("Authorization: AWS4-HMAC-SHA256 [REDACTED]"),
        "{scrubbed}"
    );
    for leaked in [
        "quoted_spaced_45",
        "single_45",
        "colon_45",
        "nested_esc_45",
        "nested_tok_45",
        "line1_tok_45",
        "cont_line2_45",
        "cHJveHlfNDVfdGVzdA==",
        "proxy_cont_45",
        "123456:SHORT_BOT_45",
        "SHORT_BOT_45",
        "AKIAWAVE45KEY",
        "deadbeef45001122",
    ] {
        assert!(
            !scrubbed.contains(leaked),
            "scrub_command_output leaked {leaked:?}: {scrubbed}"
        );
    }
    assert_eq!(scrub_command_output(&scrubbed), scrubbed);
}

#[test]
fn test_wave45_redteam4_scrub_command_output_redaction_parity() {
    let raw = concat!(
        "status=ok\n",
        "Cookie: \"a\"=1; qdb_session=SECRET_COOK_PARITY\r\n cont_cook=2\r\n",
        "Set-Cookie: \"session=SECRET_SETCOOK_PARITY\"\r\n",
        "Authorization: Bearer \"quoted_bearer_parity\"\r\n",
        "Proxy-Authorization: Basic 'cHJveHk6cGFzcw=='\r\n",
        "Bearer \"bare_quoted_bearer_parity\"\r\n",
        "token: \\\"colon_esc_parity\\\"\r\n",
        "access-token:\r\n POST_COLON_FOLD_PARITY\r\n",
        "Proxy-Authorization:\r\n Basic cG9zdF9jb2xvbl9wYXJpdHk=\r\n",
        "access-token: \"q1_parity\"\r\n q2_fold_parity\r\n",
        "Host: api.dhan.co\n"
    );
    let scrubbed = scrub_command_output(raw);
    assert!(scrubbed.contains("status=ok"), "{scrubbed}");
    assert!(scrubbed.contains("Host: api.dhan.co"), "{scrubbed}");
    for leaked in [
        "SECRET_COOK_PARITY",
        "cont_cook=2",
        "SECRET_SETCOOK_PARITY",
        "quoted_bearer_parity",
        "cHJveHk6cGFzcw==",
        "bare_quoted_bearer_parity",
        "colon_esc_parity",
        "POST_COLON_FOLD_PARITY",
        "cG9zdF9jb2xvbl9wYXJpdHk=",
        "q1_parity",
        "q2_fold_parity",
    ] {
        assert!(
            !scrubbed.contains(leaked),
            "scrub_command_output leaked {leaked:?}: {scrubbed}"
        );
    }
    assert_eq!(scrub_command_output(&scrubbed), scrubbed);
}
