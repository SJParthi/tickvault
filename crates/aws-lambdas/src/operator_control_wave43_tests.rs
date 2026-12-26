#![cfg(test)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use chrono::{DateTime, TimeDelta, TimeZone, Utc};
use serde_json::{Value, json};

use super::wave43_helpers::{
    MAX_COMMAND_ID_LEN, MIN_POLL_INTERVAL_MS, capture_window_with_muhurat_tail,
    has_supplied_auth_header, is_valid_command_id, scrub_command_output, ssm_shell_sync_bounded,
};
use super::*;

struct CountingSecretShell {
    secret: String,
    rotated: Option<String>,
    newer_calls: AtomicUsize,
    invocations: AtomicUsize,
    cmd_output: (String, String, String),
    guard: AuthFailureGuard,
}

impl CountingSecretShell {
    fn new(secret: &str, rotated: Option<&str>) -> Self {
        Self {
            secret: secret.to_string(),
            rotated: rotated.map(str::to_string),
            newer_calls: AtomicUsize::new(0),
            invocations: AtomicUsize::new(0),
            cmd_output: ("Success".to_string(), "ok".to_string(), String::new()),
            guard: AuthFailureGuard::new(),
        }
    }
}

impl OpsShell for CountingSecretShell {
    fn auth_failures(&self) -> &AuthFailureGuard {
        &self.guard
    }
    async fn control_secret(&self) -> String {
        self.secret.clone()
    }
    async fn newer_control_secret(&self, used: &str) -> Option<String> {
        self.newer_calls.fetch_add(1, Ordering::SeqCst);
        self.rotated.clone().filter(|r| r != used)
    }
    fn market_hours_now(&self) -> bool {
        false
    }
    fn capture_window_now(&self) -> bool {
        false
    }
    fn data_destructive_locked_now(&self) -> bool {
        false
    }
    fn data_wipes_authorized(&self) -> bool {
        false
    }
    fn now_epoch(&self) -> i64 {
        1_800_000_000
    }
    fn env(&self, _key: &str) -> String {
        String::new()
    }
    async fn ec2_start(&self) -> Result<(), String> {
        Ok(())
    }
    async fn ec2_stop(&self) -> Result<(), String> {
        Ok(())
    }
    async fn write_owner_stop(&self, _value: &str) -> Result<(), String> {
        Ok(())
    }
    async fn ec2_reboot(&self) -> Result<(), String> {
        Ok(())
    }
    async fn instance_state(&self) -> Result<String, String> {
        Ok("running".to_string())
    }
    async fn ssm_shell(&self, _commands: &[String]) -> Result<String, String> {
        Ok("cmd-123".to_string())
    }
    async fn ssm_shell_sync(&self, _commands: &[String], _timeout_secs: f64) -> String {
        String::new()
    }
    async fn command_invocation(
        &self,
        _command_id: &str,
    ) -> Result<(String, String, String), String> {
        self.invocations.fetch_add(1, Ordering::SeqCst);
        Ok(self.cmd_output.clone())
    }
    async fn firing_alarms(&self) -> Option<Vec<String>> {
        Some(Vec::new())
    }
    async fn month_to_date_cost(&self) -> String {
        String::new()
    }
    async fn binary_sha(&self) -> String {
        String::new()
    }
    async fn main_sha(&self) -> String {
        String::new()
    }
    fn portal_sha(&self) -> String {
        String::new()
    }
}

#[tokio::test]
async fn test_wave43_unauthenticated_post_skips_newer_control_secret_reread() {
    let shell = CountingSecretShell::new("old-secret-test", Some("new-secret-test"));

    // 1. Missing Authorization header -> 401, ZERO newer_control_secret() SSM rereads.
    let no_auth = json!({
        "requestContext": {"http": {"method": "POST", "sourceIp": "198.51.100.1"}},
        "headers": {},
        "body": json!({"action": "status"}).to_string(),
    });
    assert_eq!(route(&no_auth, &shell).await["statusCode"], json!(401));
    assert_eq!(shell.newer_calls.load(Ordering::SeqCst), 0);

    // 2. Whitespace-only, non-Bearer, blank-Bearer, and null Authorization headers -> 401, ZERO rereads.
    for (idx, auth_val) in [
        json!("   \t  "),
        json!("Basic dGVzdDp0ZXN0"),
        json!("Token new-secret-test"),
        json!("Bearer "),
        json!("Bearer   \t "),
        json!("bearer new-secret-test"),
        Value::Null,
    ]
    .into_iter()
    .enumerate()
    {
        let ev = json!({
            "requestContext": {"http": {"method": "POST", "sourceIp": format!("198.51.100.{}", 20 + idx)}},
            "headers": {"authorization": auth_val},
            "body": json!({"action": "status"}).to_string(),
        });
        assert!(
            !has_supplied_auth_header(&ev["headers"]),
            "must reject non-Bearer/blank auth header: {}",
            ev["headers"]
        );
        assert_eq!(route(&ev, &shell).await["statusCode"], json!(401));
        assert_eq!(shell.newer_calls.load(Ordering::SeqCst), 0);
    }

    // 3. Duplicate case-variant Authorization headers -> 401, ZERO newer_control_secret() rereads.
    let dup_auth = json!({
        "requestContext": {"http": {"method": "POST", "sourceIp": "198.51.100.3"}},
        "headers": {
            "authorization": "Bearer new-secret-test",
            "Authorization": "Bearer wrong"
        },
        "body": json!({"action": "status"}).to_string(),
    });
    assert!(!has_supplied_auth_header(&dup_auth["headers"]));
    assert_eq!(route(&dup_auth, &shell).await["statusCode"], json!(401));
    assert_eq!(shell.newer_calls.load(Ordering::SeqCst), 0);

    // 4. Non-empty rotated Bearer token -> invokes newer_control_secret() ONCE and succeeds (200).
    let rotated_auth = json!({
        "requestContext": {"http": {"method": "POST", "sourceIp": "198.51.100.4"}},
        "headers": {"Authorization": "Bearer new-secret-test"},
        "body": json!({"action": "status"}).to_string(),
    });
    assert!(has_supplied_auth_header(&rotated_auth["headers"]));
    assert_eq!(route(&rotated_auth, &shell).await["statusCode"], json!(200));
    assert_eq!(shell.newer_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn test_wave43_command_status_validates_command_id_and_scrubs_stdout_tail() {
    // Pure command_id validator checks.
    assert!(is_valid_command_id("a1b2c3d4-e5f6-7890-abcd-ef1234567890"));
    assert!(is_valid_command_id(&"a".repeat(MAX_COMMAND_ID_LEN)));
    for bad in [
        "",
        &"a".repeat(MAX_COMMAND_ID_LEN + 1),
        "cmd_with_underscore",
        "cmd with space",
        "../etc/passwd",
        "cmd;id",
        "cmd\nline",
        "cmd/slash",
    ] {
        assert!(!is_valid_command_id(bad), "must reject command_id {bad:?}");
    }

    let mut shell = CountingSecretShell::new("test-secret-key", None);
    let fake_jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.fake_sig_abc12345";
    let fake_aws = "AKIA0000000000000001";
    let fake_gh = "ghp_0123456789abcdef0123456789abcdef";
    let fake_tg = "123456789:AAFakeTelegramBotTokenValue12345";
    let fake_pem =
        "-----BEGIN RSA PRIVATE KEY-----\nMIIEfakekeymaterial\n-----END RSA PRIVATE KEY-----";
    shell.cmd_output = (
        "Success".to_string(),
        format!(
            "line1 ok\nAuthorization: Bearer supersecretbearervalue123\n{fake_jwt}\n\
             aws={fake_aws} gh={fake_gh} tg={fake_tg}\n\
             postgres://admin:superpass123@db.internal:5432/tv\n\
             password=my_secret_pw pin=654321 access_token=tok_val_999\n{fake_pem}\n"
        ),
        "stderr clean".to_string(),
    );

    let call = |cid: &str| {
        json!({
            "requestContext": {"http": {"method": "POST", "sourceIp": "198.51.100.10"}},
            "headers": {"authorization": "Bearer test-secret-key"},
            "body": json!({"action": "command-status", "command_id": cid}).to_string(),
        })
    };

    // Invalid command_id fails 400 BEFORE touching SSM.
    let bad_resp = route(&call("bad/command;id"), &shell).await;
    assert_eq!(bad_resp["statusCode"], json!(400));
    assert_eq!(shell.invocations.load(Ordering::SeqCst), 0);

    // Oversized 65-char command_id fails 400 BEFORE touching SSM.
    let long_id = "a".repeat(MAX_COMMAND_ID_LEN + 1);
    let long_resp = route(&call(&long_id), &shell).await;
    assert_eq!(long_resp["statusCode"], json!(400));
    assert_eq!(shell.invocations.load(Ordering::SeqCst), 0);

    // Valid command_id succeeds and scrubs all secret patterns from stdout_tail.
    let ok_resp = route(&call("a1b2c3d4-e5f6-7890-abcd-ef1234567890"), &shell).await;
    assert_eq!(ok_resp["statusCode"], json!(200));
    assert_eq!(shell.invocations.load(Ordering::SeqCst), 1);
    let body: Value = serde_json::from_str(ok_resp["body"].as_str().unwrap()).unwrap();
    let tail = body["stdout_tail"].as_str().unwrap();
    assert!(tail.contains("line1 ok"), "normal output preserved: {tail}");
    assert!(tail.contains("stderr clean"), "stderr preserved: {tail}");
    for leaked in [
        "supersecretbearervalue123",
        "fake_sig_abc12345",
        fake_aws,
        fake_gh,
        fake_tg,
        "superpass123",
        "my_secret_pw",
        "654321",
        "tok_val_999",
        "MIIEfakekeymaterial",
    ] {
        assert!(
            !tail.contains(leaked),
            "stdout_tail leaked secret {leaked:?}: {tail}"
        );
    }

    // Direct helper sanity check.
    let scrubbed = scrub_command_output("normal text only");
    assert_eq!(scrubbed, "normal text only");

    // Expanded scrubbing: JSON-quoted keys, underscore env vars, bare totp=,
    // AWS STS/IMDS keys, quoted values with spaces, and truncated PEM blocks.
    let expanded_raw = concat!(
        "status=healthy count=42\n",
        "{\"access_token\": \"fake_json_tok_abc\", \"pin\": \"778899\", \"ok\": true}\n",
        "DHAN_PIN=112233 DHAN_TOTP_SECRET=FAKETOTPSEED123456 ",
        "DHAN_ACCESS_TOKEN=fake_env_jwt_xyz OPERATOR_CONTROL_SECRET=fake_op_ctrl_sec\n",
        "url=https://auth.example.test?totp=998877&client=1\n",
        "{\"SecretAccessKey\": \"fakeStsSecretKeyVal/123+456\", \"SessionToken\": \"fakeStsSessionTokVal==\"}\n",
        "password=\"my fake secret pass\" passwd='another fake pass' user=alice\n",
        "before_trunc_pem\n",
        "-----BEGIN EC PRIVATE KEY-----\n",
        "MHcCAQEEIfakeTruncatedMaterialLine1\n",
        "fakeTruncatedMaterialLine2WithoutEndMarker",
    );
    let expanded = scrub_command_output(expanded_raw);
    assert!(expanded.contains("status=healthy count=42"), "{expanded}");
    assert!(expanded.contains("\"ok\": true"), "{expanded}");
    assert!(expanded.contains("user=alice"), "{expanded}");
    assert!(expanded.contains("before_trunc_pem"), "{expanded}");
    for leaked in [
        "fake_json_tok_abc",
        "778899",
        "112233",
        "FAKETOTPSEED123456",
        "fake_env_jwt_xyz",
        "fake_op_ctrl_sec",
        "998877",
        "fakeStsSecretKeyVal",
        "fakeStsSessionTokVal",
        "my fake secret pass",
        "another fake pass",
        "MHcCAQEEIfakeTruncatedMaterialLine1",
        "fakeTruncatedMaterialLine2WithoutEndMarker",
    ] {
        assert!(
            !expanded.contains(leaked),
            "scrub_command_output leaked {leaked:?}: {expanded}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn test_wave43_ssm_shell_sync_bounded_enforces_deadline_on_stalled_calls() {
    // 1. Stalled command dispatch times out at total budget.
    let start = tokio::time::Instant::now();
    let out = ssm_shell_sync_bounded(
        3.0,
        0.5,
        std::future::pending::<Result<String, String>>,
        |_| async { Ok(("Success".to_string(), "never".to_string(), String::new())) },
    )
    .await;
    assert_eq!(out, "");
    assert_eq!(start.elapsed(), Duration::from_secs(3));

    // 2. Fast dispatch + stalled get_command_invocation caps at remaining deadline.
    let start2 = tokio::time::Instant::now();
    let out2 = ssm_shell_sync_bounded(
        2.0,
        0.4,
        || async { Ok("cmd-1".to_string()) },
        |_| std::future::pending::<Result<(String, String, String), String>>(),
    )
    .await;
    assert_eq!(out2, "");
    assert_eq!(start2.elapsed(), Duration::from_secs(2));

    // 3. Zero / negative / sub-ns / NaN / INFINITY / f64::MAX / Instant-overflow timeout returns "" without panicking or calling send_cmd.
    let called = AtomicUsize::new(0);
    for bad in [
        0.0,
        -1.0,
        1e-12,
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::MAX,
        1e30,
        1e19,
    ] {
        let out = ssm_shell_sync_bounded(
            bad,
            0.4,
            || async {
                called.fetch_add(1, Ordering::SeqCst);
                Ok("cmd".to_string())
            },
            |_| async { Ok(("Success".to_string(), "x".to_string(), String::new())) },
        )
        .await;
        assert_eq!(
            out, "",
            "invalid/overflow timeout {bad:?} must return empty"
        );
    }
    assert_eq!(called.load(Ordering::SeqCst), 0);

    // 4. Invalid / zero / negative / sub-ms / f64::MAX poll_interval_secs clamps to MIN_POLL_INTERVAL_MS (no spin-loop or panic).
    for bad_poll in [0.0, -0.5, f64::NAN, f64::INFINITY, f64::MAX, 0.000_1, 0.01] {
        let polls = AtomicUsize::new(0);
        let t0 = tokio::time::Instant::now();
        let out = ssm_shell_sync_bounded(
            0.35,
            bad_poll,
            || async { Ok("cmd-clamp".to_string()) },
            |_| {
                polls.fetch_add(1, Ordering::SeqCst);
                async { Ok(("InProgress".to_string(), String::new(), String::new())) }
            },
        )
        .await;
        assert_eq!(out, "");
        assert_eq!(t0.elapsed(), Duration::from_millis(350));
        // With 350ms total budget and 100ms clamped poll step, at most 3 polls fit (100ms, 200ms, 300ms).
        let n = polls.load(Ordering::SeqCst);
        assert!(
            (1..=3).contains(&n),
            "bad poll_interval_secs {bad_poll:?} must clamp to {MIN_POLL_INTERVAL_MS}ms (got {n} polls)"
        );
    }

    // 5. Normal InProgress -> Success completes promptly with combined stdout+stderr.
    let poll_n = AtomicUsize::new(0);
    let ok_out = ssm_shell_sync_bounded(
        5.0,
        0.4,
        || async { Ok("cmd-ok".to_string()) },
        |_| {
            let n = poll_n.fetch_add(1, Ordering::SeqCst);
            async move {
                if n == 0 {
                    Ok(("InProgress".to_string(), String::new(), String::new()))
                } else {
                    Ok((
                        "Success".to_string(),
                        "out\n".to_string(),
                        "err".to_string(),
                    ))
                }
            }
        },
    )
    .await;
    assert_eq!(ok_out, "out\nerr");
}

#[test]
fn test_wave43_capture_window_with_muhurat_tail_matches_data_destructive_lock() {
    let ist = |y: i32, mo: u32, d: u32, h: u32, mi: u32| -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, mo, d, h, mi, 0).single().unwrap()
            - TimeDelta::seconds(IST_OFFSET_SECS)
    };
    let late_cfg = "2026-11-08@22:30-23:30";
    let post_midnight_tail = ist(2026, 11, 9, 0, 15);
    let in_day = is_capture_window(post_midnight_tail)
        || crate::muhurat_window::is_muhurat_date_raw(post_midnight_tail, late_cfg);
    assert!(
        !in_day,
        "precondition: 00:15 IST next day is outside weekday capture window and Muhurat calendar date"
    );
    assert!(
        capture_window_with_muhurat_tail(in_day, post_midnight_tail, late_cfg),
        "capture_window_now must remain active through post-midnight Muhurat tail"
    );
    assert!(
        is_data_destructive_locked_with_muhurat(post_midnight_tail, late_cfg),
        "must match data_destructive_locked_now parity"
    );

    let quiet_evening = ist(2026, 11, 9, 20, 0);
    let quiet_in_day = is_capture_window(quiet_evening)
        || crate::muhurat_window::is_muhurat_date_raw(quiet_evening, late_cfg);
    assert!(!capture_window_with_muhurat_tail(
        quiet_in_day,
        quiet_evening,
        late_cfg
    ));
}

#[test]
fn test_wave43_aws_shell_and_wave42_helpers_use_aws_error_text_not_raw_debug() {
    use crate::test_support::{
        EnvVarGuard, aws_env_guards, ec2_error, env_lock, json_error, start_loopback_aws,
    };
    let _lock = env_lock();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let (endpoint, _) = start_loopback_aws(|req| {
                if req.target.is_empty() {
                    ec2_error("UnauthorizedOperation", "loopback refusal")
                } else {
                    json_error("AccessDeniedException", "loopback refusal")
                }
            })
            .await;
            let _aws = aws_env_guards(&endpoint);
            let _inst = EnvVarGuard::set("INSTANCE_ID", Some("i-0wave43test"));
            let shell = AwsShell::new().await;

            for err in [
                shell.ec2_start().await.expect_err("start refused"),
                shell.ec2_stop().await.expect_err("stop refused"),
                shell.ec2_reboot().await.expect_err("reboot refused"),
                shell.instance_state().await.expect_err("describe refused"),
                shell
                    .ssm_shell(&["echo hi".to_string()])
                    .await
                    .expect_err("ssm shell dispatch refused"),
                shell
                    .command_invocation("cmd-1")
                    .await
                    .expect_err("get_command_invocation refused"),
            ] {
                assert!(
                    !err.contains("ServiceError(") && !err.contains("raw: Response"),
                    "AWS error must use aws_error_text Display chain, never raw Debug: {err}"
                );
                assert!(
                    err.contains("loopback refusal"),
                    "AWS refusal message must be preserved: {err}"
                );
            }
        });
}
