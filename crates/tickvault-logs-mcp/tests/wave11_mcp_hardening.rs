//! Wave-11 PR #2 MCP hardening regression tests.
//!
//! Covers:
//! - `cancel_query` blocked by read-only SQL gate (`is_safe_sql`).
//! - Non-positive `cap` in `cap_sql_rows_with` clamps safely to `>= 1`.
//! - `tool_git_recent_log` clamps negative/zero limits safely instead of
//!   injecting `--` options into `git log`.

use std::path::PathBuf;

use tickvault_logs_mcp::config::{Ctx, EndpointsConfig};
use tickvault_logs_mcp::sql_gate::{cap_sql_rows_with, is_safe_sql};
use tickvault_logs_mcp::tools::tool_git_recent_log;

#[test]
fn sql_gate_blocks_cancel_query_and_clamps_non_positive_cap() {
    assert!(
        !is_safe_sql("SELECT cancel_query(42)"),
        "cancel_query must be blocked in the read-only SQL gate"
    );
    assert!(
        !is_safe_sql("WITH x AS (SELECT 1) SELECT CANCEL_QUERY(1) FROM x"),
        "uppercase CANCEL_QUERY must be blocked"
    );
    assert!(is_safe_sql("SELECT count() FROM ticks"));

    // Non-positive cap must clamp to 1 rather than inverting negative LIMIT.
    assert_eq!(
        cap_sql_rows_with("SELECT * FROM ticks LIMIT -5", 0),
        "SELECT * FROM ticks LIMIT -1"
    );
    assert_eq!(
        cap_sql_rows_with("SELECT * FROM ticks LIMIT 5", -10),
        "SELECT * FROM ticks LIMIT 1"
    );
}

#[test]
fn tool_git_recent_log_clamps_negative_and_zero_limits() {
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repo root");
    let ctx = Ctx {
        repo_root,
        cfg: EndpointsConfig::default(),
    };

    let neg = tool_git_recent_log(&ctx, -5);
    assert_eq!(neg["ok"], serde_json::json!(true), "neg limit resp: {neg}");
    assert_eq!(neg["count"], serde_json::json!(1));

    let zero = tool_git_recent_log(&ctx, 0);
    assert_eq!(
        zero["ok"],
        serde_json::json!(true),
        "zero limit resp: {zero}"
    );
    assert_eq!(zero["count"], serde_json::json!(1));
}
