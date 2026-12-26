#![cfg(test)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use chrono::{DateTime, TimeDelta, TimeZone, Utc};
use serde_json::{Value, json};

use super::wave43_helpers::{
    AWS_STATUS_ALARMS_TIMEOUT_SECS, AWS_STATUS_BUDGETS_TIMEOUT_SECS, AWS_STATUS_SSM_TIMEOUT_SECS,
    MAIN_SHA_FAIL_COOLDOWN_SECS, MAX_COMMAND_ID_LEN, MIN_POLL_INTERVAL_MS, MainShaCache,
    capture_window_with_muhurat_tail, has_supplied_auth_header, is_valid_command_id,
    parse_github_ref_sha, scrub_command_output, ssm_shell_sync_bounded,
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

#[tokio::test]
async fn test_wave44_logs_and_view_recent_errors_redact_secrets() {
    struct SyncOutputShell {
        secret: String,
        sync_output: String,
        guard: AuthFailureGuard,
    }
    impl OpsShell for SyncOutputShell {
        fn auth_failures(&self) -> &AuthFailureGuard {
            &self.guard
        }
        async fn control_secret(&self) -> String {
            self.secret.clone()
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
            Ok("cmd-1".to_string())
        }
        async fn ssm_shell_sync(&self, _commands: &[String], _timeout_secs: f64) -> String {
            self.sync_output.clone()
        }
        async fn command_invocation(
            &self,
            _command_id: &str,
        ) -> Result<(String, String, String), String> {
            Ok(("Success".to_string(), String::new(), String::new()))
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

    let fake_bearer_val = concat!("supersecret", "wave44bearervalue99");
    let fake_jwt = concat!(
        "eyJhbGciOiJIUzI1NiJ9.",
        "eyJzdWIiOiJ3YXZlNDQifQ.",
        "fake_wave44_sig_xyz9"
    );
    let fake_akia = concat!("AK", "IA0000000000000044");
    let fake_tg = concat!("987654321:", "AAFakeWave44TelegramBotTokenVal99");
    let leaked_payload = format!(
        "normal log line ok\n\
         Authorization: Bearer {fake_bearer_val}\n\
         jwt={fake_jwt}\n\
         aws_key={fake_akia} tg={fake_tg}\n"
    );

    // 1. action: "logs" scrubs raw output.
    let logs_shell = SyncOutputShell {
        secret: "wave44-test-secret".to_string(),
        sync_output: leaked_payload.clone(),
        guard: AuthFailureGuard::new(),
    };
    let logs_ev = json!({
        "requestContext": {"http": {"method": "POST", "sourceIp": "198.51.100.44"}},
        "headers": {"authorization": "Bearer wave44-test-secret"},
        "body": json!({"action": "logs"}).to_string(),
    });
    let logs_resp = route(&logs_ev, &logs_shell).await;
    assert_eq!(logs_resp["statusCode"], json!(200));
    let logs_body: Value = serde_json::from_str(logs_resp["body"].as_str().unwrap()).unwrap();
    let raw = logs_body["raw"].as_str().unwrap();
    assert!(raw.contains("normal log line ok"), "{raw}");
    for secret in [fake_bearer_val, "fake_wave44_sig_xyz9", fake_akia, fake_tg] {
        assert!(
            !raw.contains(secret),
            "action=logs leaked {secret:?} in raw: {raw}"
        );
    }

    // 2. parse_view + action: "status" / "view" scrub ERRORS_BEGIN..ERRORS_END.
    let view_stdout = format!(
        "APP=active\nTICKS_TODAY=100\nDEPTH_TODAY=20\n\
         ERRORS_BEGIN\n\
         benign error context\n\
         Authorization: Bearer {fake_bearer_val}\n\
         {fake_jwt}\n\
         {fake_akia}\n\
         {fake_tg}\n\
         ERRORS_END\n"
    );
    let parsed = parse_view(&view_stdout);
    let parsed_errs = serde_json::to_string(&parsed["recent_errors"]).unwrap();
    assert!(
        parsed_errs.contains("benign error context"),
        "{parsed_errs}"
    );
    for secret in [fake_bearer_val, "fake_wave44_sig_xyz9", fake_akia, fake_tg] {
        assert!(
            !parsed_errs.contains(secret),
            "parse_view leaked {secret:?} in recent_errors: {parsed_errs}"
        );
    }

    let view_shell = SyncOutputShell {
        secret: "wave44-test-secret".to_string(),
        sync_output: view_stdout,
        guard: AuthFailureGuard::new(),
    };
    for action in ["status", "view"] {
        let ev = json!({
            "requestContext": {"http": {"method": "POST", "sourceIp": "198.51.100.45"}},
            "headers": {"authorization": "Bearer wave44-test-secret"},
            "body": json!({"action": action}).to_string(),
        });
        let r = route(&ev, &view_shell).await;
        assert_eq!(r["statusCode"], json!(200));
        let body_str = r["body"].as_str().unwrap();
        assert!(body_str.contains("benign error context"), "{body_str}");
        for secret in [fake_bearer_val, "fake_wave44_sig_xyz9", fake_akia, fake_tg] {
            assert!(
                !body_str.contains(secret),
                "action={action} leaked {secret:?}: {body_str}"
            );
        }
    }
}

#[test]
fn test_wave44_main_sha_uses_git_ref_endpoint_no_proxy_and_negative_cache() {
    // 1. Source ratchet: /commits/ must never reappear in operator_control.rs;
    //    /git/ref/heads/main and .no_proxy() must stay wired.
    let src = include_str!("operator_control.rs");
    let prod = src
        .split("\nmod tests {")
        .next()
        .expect("operator_control.rs production region exists");
    assert!(
        !src.contains(concat!("/", "commits", "/")),
        "operator_control.rs must use /git/ref/heads/main, never /commits/"
    );
    assert!(
        prod.contains("/git/ref/heads/main"),
        "operator_control.rs must fetch /git/ref/heads/main"
    );
    let shell_new = prod
        .find("pub async fn new() -> Self")
        .expect("AwsShell::new exists");
    let client_block = &prod[shell_new..shell_new + 350];
    assert!(
        client_block.contains(".no_proxy()"),
        "AwsShell::new reqwest client must disable proxy env overrides via .no_proxy()"
    );

    // 2. /git/ref/heads/main JSON parsing (/object/sha).
    let full_sha = "988ca6338dc1f8ed9905aae682f6f44f404308d0";
    assert_eq!(
        parse_github_ref_sha(&json!({
            "ref": "refs/heads/main",
            "object": {"sha": full_sha, "type": "commit"}
        }))
        .as_deref(),
        Some(full_sha)
    );
    assert_eq!(
        parse_github_ref_sha(&json!({"object": {"sha": format!("  {full_sha}  ")}})).as_deref(),
        Some(full_sha)
    );
    for bad in [
        json!({"sha": full_sha}),
        json!({"object": {"sha": "988ca63"}}),
        json!({"object": {"sha": "988CA6338DC1F8ED9905AAE682F6F44F404308D0"}}),
        json!({"object": {"sha": "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz"}}),
        json!({"object": {"sha": ""}}),
        json!({}),
    ] {
        assert_eq!(parse_github_ref_sha(&bad), None, "must reject {bad}");
    }

    // 3. 15s negative-cache cooldown prevents unauthenticated GET / GitHub stampede.
    let mut cache = MainShaCache::default();
    let t0 = std::time::Instant::now();
    assert_eq!(cache.lookup(t0), None);

    // Failed cold fetch degrades to "unknown" and serves cached "unknown" for 15s.
    assert_eq!(cache.record_failure(t0), "unknown");
    assert_eq!(
        cache.lookup(t0 + Duration::from_secs(14)),
        Some("unknown".to_string()),
        "inside 15s negative-cache cooldown must skip GitHub fetch"
    );
    assert_eq!(
        cache.lookup(t0 + Duration::from_secs_f64(MAIN_SHA_FAIL_COOLDOWN_SECS)),
        None,
        "after 15s cooldown expires, lookup must permit a retry"
    );

    // Successful fetch populates positive cache and clears failure cooldown.
    let t1 = t0 + Duration::from_secs(20);
    cache.record_success(full_sha.to_string(), t1);
    assert_eq!(
        cache.lookup(t1 + Duration::from_secs(30)),
        Some(full_sha.to_string())
    );

    // After 60s positive TTL expires, a failed refresh falls back to stale SHA
    // (<= 600s max-age) AND arms the 15s negative cooldown so retries don't stampede.
    let t2 = t1 + Duration::from_secs(65);
    assert_eq!(cache.lookup(t2), None);
    assert_eq!(cache.record_failure(t2), full_sha);
    assert_eq!(
        cache.lookup(t2 + Duration::from_secs(10)),
        Some(full_sha.to_string())
    );
    assert_eq!(cache.lookup(t2 + Duration::from_secs(16)), None);

    // Beyond 600s hard max-age, failed refresh degrades to "unknown" with cooldown.
    let t3 = t1 + Duration::from_secs(605);
    assert_eq!(cache.record_failure(t3), "unknown");
    assert_eq!(
        cache.lookup(t3 + Duration::from_secs(5)),
        Some("unknown".to_string())
    );
}

#[tokio::test(start_paused = true)]
async fn test_wave44_aws_status_runs_concurrently_and_bounds_stalled_legs_to_8s() {
    struct DelayedAwsStatusShell {
        secret: String,
        alarms_delay: Option<Duration>,
        ssm_delay: Option<Duration>,
        cost_delay: Option<Duration>,
        guard: AuthFailureGuard,
    }
    impl OpsShell for DelayedAwsStatusShell {
        fn auth_failures(&self) -> &AuthFailureGuard {
            &self.guard
        }
        async fn control_secret(&self) -> String {
            self.secret.clone()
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
            Ok("cmd-1".to_string())
        }
        async fn ssm_shell_sync(&self, _commands: &[String], _timeout_secs: f64) -> String {
            match self.ssm_delay {
                Some(d) => {
                    tokio::time::sleep(d).await;
                    "DISK_USED=12G\nDISK_FREE=48G\nDISK_PCT=20%\nDB_SIZE=8G\n".to_string()
                }
                None => std::future::pending().await,
            }
        }
        async fn command_invocation(
            &self,
            _command_id: &str,
        ) -> Result<(String, String, String), String> {
            Ok(("Success".to_string(), String::new(), String::new()))
        }
        async fn firing_alarms(&self) -> Option<Vec<String>> {
            Some(Vec::new())
        }
        async fn firing_alarms_paged(&self) -> Option<(Vec<String>, bool)> {
            match self.alarms_delay {
                Some(d) => {
                    tokio::time::sleep(d).await;
                    Some((vec!["tv-prod-test-alarm".to_string()], false))
                }
                None => std::future::pending().await,
            }
        }
        async fn month_to_date_cost(&self) -> String {
            match self.cost_delay {
                Some(d) => {
                    tokio::time::sleep(d).await;
                    "12.34 of $66 (as of 26 Dec)".to_string()
                }
                None => std::future::pending().await,
            }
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

    let ev = json!({
        "requestContext": {"http": {"method": "POST", "sourceIp": "198.51.100.55"}},
        "headers": {"authorization": "Bearer wave44-status-secret"},
        "body": json!({"action": "aws_status"}).to_string(),
    });

    // 1. Concurrency proof: three 5s legs finish together in 5s, not 15s.
    let concurrent_shell = DelayedAwsStatusShell {
        secret: "wave44-status-secret".to_string(),
        alarms_delay: Some(Duration::from_secs(5)),
        ssm_delay: Some(Duration::from_secs(5)),
        cost_delay: Some(Duration::from_secs(5)),
        guard: AuthFailureGuard::new(),
    };
    let t0 = tokio::time::Instant::now();
    let r1 = route(&ev, &concurrent_shell).await;
    assert_eq!(t0.elapsed(), Duration::from_secs(5));
    assert_eq!(r1["statusCode"], json!(200));
    let b1: Value = serde_json::from_str(r1["body"].as_str().unwrap()).unwrap();
    assert_eq!(b1["alarms_firing"], json!(["tv-prod-test-alarm"]));
    assert_eq!(b1["cost_mtd_usd"], json!("12.34 of $66 (as of 26 Dec)"));
    assert_eq!(b1["disk_free_gb"], json!("48"));

    // 2. All three legs stall forever -> bounded strictly at max(8s, 6s, 8s) = 8s with fail-soft 200.
    let stalled_shell = DelayedAwsStatusShell {
        secret: "wave44-status-secret".to_string(),
        alarms_delay: None,
        ssm_delay: None,
        cost_delay: None,
        guard: AuthFailureGuard::new(),
    };
    let max_cap = AWS_STATUS_ALARMS_TIMEOUT_SECS
        .max(AWS_STATUS_BUDGETS_TIMEOUT_SECS)
        .max(AWS_STATUS_SSM_TIMEOUT_SECS);
    assert_eq!(max_cap, 8);
    let t1 = tokio::time::Instant::now();
    let r2 = route(&ev, &stalled_shell).await;
    assert_eq!(t1.elapsed(), Duration::from_secs(8));
    assert_eq!(r2["statusCode"], json!(200));
    let b2: Value = serde_json::from_str(r2["body"].as_str().unwrap()).unwrap();
    assert_eq!(b2["ok"], json!(true));
    assert_eq!(b2["alarms_firing"], Value::Null);
    assert_eq!(b2["alarms_firing_truncated"], json!(false));
    assert_eq!(b2["cost_mtd_usd"], json!(""));
    assert_eq!(b2["disk_free_gb"], json!(""));

    // 3. Partial stall: SSM stalls (>6s) while alarms + budgets succeed in 1s -> finishes at 6s with partial data.
    let ssm_stalled = DelayedAwsStatusShell {
        secret: "wave44-status-secret".to_string(),
        alarms_delay: Some(Duration::from_secs(1)),
        ssm_delay: None,
        cost_delay: Some(Duration::from_secs(1)),
        guard: AuthFailureGuard::new(),
    };
    let t2 = tokio::time::Instant::now();
    let r3 = route(&ev, &ssm_stalled).await;
    assert_eq!(
        t2.elapsed(),
        Duration::from_secs(AWS_STATUS_SSM_TIMEOUT_SECS)
    );
    assert_eq!(r3["statusCode"], json!(200));
    let b3: Value = serde_json::from_str(r3["body"].as_str().unwrap()).unwrap();
    assert_eq!(b3["alarms_firing"], json!(["tv-prod-test-alarm"]));
    assert_eq!(b3["cost_mtd_usd"], json!("12.34 of $66 (as of 26 Dec)"));
    assert_eq!(b3["disk_free_gb"], json!(""));
}
