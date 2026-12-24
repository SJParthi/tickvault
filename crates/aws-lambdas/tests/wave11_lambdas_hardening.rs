//! Wave-11 PR #2 AWS Lambda hardening regression tests.
//!
//! Covers:
//! - `qdb_console_front`: unauthenticated `GET /` visits and legitimately
//!   expired signed session cookies do NOT trigger 429 self-lockout, while
//!   forged cookies and bad `Authorization` headers still trip the guard;
//!   mixed-case `Authorization` headers authenticate cleanly.
//! - `hard_stop_guard`: missing `INSTANCE_ID` returns `Err`; empty
//!   `ALERTS_TOPIC_ARN` still executes emergency EC2 budget-breach stop,
//!   budget-stop latch write, and EventBridge rule disable; non-finite
//!   `budget_kill_usd` fails closed in `classify_in_window_action`.
//! - `start_watchdog`: active `keep-alive-until` skips both `daily_stop`
//!   (16:30 IST) and `stop_check` (16:45 IST) without stopping EC2.
//! - `operator_control`: `resp()` sets `cache-control: no-store` and
//!   `is_safe_sql` blocks `cancel_query`.

use std::cell::RefCell;

use chrono::{TimeZone, Utc};
use serde_json::{Value, json};
use tickvault_aws_lambdas::hard_stop_guard::{
    self, BudgetsApi, Ec2Api as GuardEc2Api, EventsApi, GuardEnv, GuardInstance,
    SnsApi as GuardSnsApi, SsmApi as GuardSsmApi, classify_in_window_action,
};
use tickvault_aws_lambdas::operator_control::{
    self, AUTH_FAILURE_LIMIT, AuthFailureGuard, AuthGate,
};
use tickvault_aws_lambdas::qdb_console_front::{self, FrontDeps, mint_signed};
use tickvault_aws_lambdas::start_watchdog::{
    self, Ec2Api as WatchdogEc2Api, InstanceDesc, SnsApi as WatchdogSnsApi,
    SsmApi as WatchdogSsmApi, WatchdogEnv,
};

struct FrontStub {
    secret: String,
    guard: AuthFailureGuard,
}

impl FrontDeps for FrontStub {
    async fn control_secret(&mut self) -> String {
        self.secret.clone()
    }
    async fn invoke_back(&mut self, _payload: Value) -> Value {
        json!({
            "status": 200,
            "headers": {"content-type": "text/html"},
            "body_b64": "b2s="
        })
    }
    fn auth_failures(&self) -> &AuthFailureGuard {
        &self.guard
    }
}

#[tokio::test]
async fn qdb_console_front_does_not_self_lockout_on_bare_get_or_expired_cookie() {
    let secret = "wave11-console-secret-0123456789";
    let mut deps = FrontStub {
        secret: secret.to_string(),
        guard: AuthFailureGuard::new(),
    };
    let now: i128 = 1_780_000_000;
    let ip = "198.51.100.7";

    // 1. Repeated bare unauthenticated GET / visits (login page load) never lock out.
    let bare_get = json!({
        "rawPath": "/",
        "requestContext": {"http": {"method": "GET", "sourceIp": ip}},
        "headers": {}
    });
    for i in 0..(AUTH_FAILURE_LIMIT + 5) {
        let r = qdb_console_front::handle_core(&bare_get, now + i128::from(i), &mut deps).await;
        assert_eq!(r["statusCode"], json!(401));
    }
    assert_eq!(deps.guard.check(ip, (now + 20) as i64), AuthGate::Allowed);

    // 2. Repeated requests carrying a validly-signed but expired session cookie never lock out.
    let expired_cookie = mint_signed(secret, "qdbsess", now - 600);
    let expired_req = json!({
        "rawPath": "/exec",
        "requestContext": {"http": {"method": "GET", "sourceIp": ip}},
        "cookies": [format!("qdb_sess={expired_cookie}")],
        "headers": {}
    });
    for i in 0..(AUTH_FAILURE_LIMIT + 5) {
        let r = qdb_console_front::handle_core(&expired_req, now + i128::from(i), &mut deps).await;
        assert_eq!(r["statusCode"], json!(401));
    }
    assert_eq!(deps.guard.check(ip, (now + 30) as i64), AuthGate::Allowed);

    // 3. Mixed-case `Authorization` header with valid secret succeeds.
    let valid_mixed_case = json!({
        "rawPath": "/",
        "requestContext": {"http": {"method": "GET", "sourceIp": ip}},
        "headers": {"Authorization": format!("Bearer {secret}")}
    });
    let ok = qdb_console_front::handle_core(&valid_mixed_case, now + 31, &mut deps).await;
    assert_eq!(ok["statusCode"], json!(200));

    // 4. Forged cookies STILL count toward brute-force lockout and trip 429.
    let forged_req = json!({
        "rawPath": "/exec",
        "requestContext": {"http": {"method": "GET", "sourceIp": ip}},
        "cookies": ["qdb_sess=1790000000.deadbeef"],
        "headers": {}
    });
    for i in 0..AUTH_FAILURE_LIMIT {
        let r =
            qdb_console_front::handle_core(&forged_req, now + 40 + i128::from(i), &mut deps).await;
        assert_eq!(r["statusCode"], json!(401));
    }
    let locked = qdb_console_front::handle_core(&forged_req, now + 60, &mut deps).await;
    assert_eq!(locked["statusCode"], json!(429));
}

#[derive(Default)]
struct GuardEc2Stub {
    stopped: RefCell<Vec<String>>,
}
impl GuardEc2Api for GuardEc2Stub {
    async fn describe(&self, _instance_id: &str) -> Result<Option<GuardInstance>, String> {
        Ok(Some(GuardInstance {
            state: "running".to_string(),
            launch_time: Some(Utc.with_ymd_and_hms(2026, 12, 7, 3, 0, 0).unwrap()),
            ..GuardInstance::default()
        }))
    }
    async fn stop_instances(&self, instance_id: &str) -> Result<(), String> {
        self.stopped.borrow_mut().push(instance_id.to_string());
        Ok(())
    }
}
#[derive(Default)]
struct GuardSnsStub {
    calls: RefCell<usize>,
}
impl GuardSnsApi for GuardSnsStub {
    async fn publish(
        &self,
        _topic_arn: &str,
        _subject: &str,
        _message: &str,
    ) -> Result<(), String> {
        *self.calls.borrow_mut() += 1;
        Ok(())
    }
}
#[derive(Default)]
struct GuardEventsStub {
    disabled: RefCell<Vec<String>>,
}
impl EventsApi for GuardEventsStub {
    async fn disable_rule(&self, name: &str) -> Result<(), String> {
        self.disabled.borrow_mut().push(name.to_string());
        Ok(())
    }
    async fn enable_rule(&self, _name: &str) -> Result<(), String> {
        Ok(())
    }
}
struct GuardBudgetsStub(f64);
impl BudgetsApi for GuardBudgetsStub {
    async fn actual_spend_usd(&self) -> Result<f64, String> {
        Ok(self.0)
    }
}
#[derive(Default)]
struct GuardSsmStub {
    puts: RefCell<Vec<(String, String)>>,
}
impl GuardSsmApi for GuardSsmStub {
    async fn get_parameter(&self, _name: &str) -> Result<String, String> {
        Err("ParameterNotFound".to_string())
    }
    async fn put_parameter(&self, name: &str, value: &str) -> Result<(), String> {
        self.puts
            .borrow_mut()
            .push((name.to_string(), value.to_string()));
        Ok(())
    }
}

#[tokio::test]
async fn hard_stop_guard_errors_on_missing_instance_id_and_still_stops_without_sns_arn() {
    assert_eq!(
        classify_in_window_action(Some(1.0), f64::NAN),
        "breach_stop"
    );
    assert_eq!(classify_in_window_action(Some(1.0), 0.0), "breach_stop");
    assert_eq!(
        classify_in_window_action(Some(f64::NAN), 62.0),
        "cost_unknown"
    );

    let now = Utc.with_ymd_and_hms(2026, 12, 7, 5, 0, 0).unwrap(); // Mon 10:30 IST (in window)
    let base_env = GuardEnv {
        instance_id: String::new(),
        alerts_topic_arn: String::new(),
        start_rule_name: "tv-prod-daily-start".to_string(),
        budget_kill_usd: 62.0,
        ping_state_param: "/tickvault/prod/budget-guard/ping-state".to_string(),
        keep_alive_param: "/tickvault/prod/keep-alive-until".to_string(),
        budget_stop_param: "/tickvault/prod/budget-stop-month".to_string(),
        drain_hold_param: "/tickvault/prod/drain-hold".to_string(),
        muhurat_sessions: String::new(),
    };
    let ec2 = GuardEc2Stub::default();
    let sns = GuardSnsStub::default();
    let events = GuardEventsStub::default();
    let budgets = GuardBudgetsStub(99.0);
    let ssm = GuardSsmStub::default();

    // Missing INSTANCE_ID returns Err so CloudWatch Lambda Errors alarm fires.
    let err = hard_stop_guard::run_guard(&base_env, &ec2, &sns, &events, &budgets, &ssm, now)
        .await
        .expect_err("empty INSTANCE_ID must fail loudly");
    assert!(err.contains("INSTANCE_ID"));

    // Empty ALERTS_TOPIC_ARN still executes emergency budget-breach EC2 stop + latch + rule disable.
    let env_no_sns = GuardEnv {
        instance_id: "i-wave11".to_string(),
        ..base_env
    };
    let out = hard_stop_guard::run_guard(&env_no_sns, &ec2, &sns, &events, &budgets, &ssm, now)
        .await
        .expect("guard runs without SNS ARN");
    assert_eq!(out["breach"], json!(true));
    assert_eq!(*ec2.stopped.borrow(), vec!["i-wave11".to_string()]);
    assert_eq!(
        *events.disabled.borrow(),
        vec!["tv-prod-daily-start".to_string()]
    );
    assert!(
        !ssm.puts.borrow().is_empty(),
        "budget-stop latch must be written"
    );
    assert_eq!(
        *sns.calls.borrow(),
        0,
        "empty ARN skips SNS publish cleanly"
    );
}

#[derive(Default)]
struct WdEc2Stub {
    stopped: RefCell<Vec<String>>,
}
impl WatchdogEc2Api for WdEc2Stub {
    async fn describe(&self, _instance_id: &str) -> Result<Option<InstanceDesc>, String> {
        Ok(Some(InstanceDesc {
            state: "running".to_string(),
            launch_time: Some(Utc.with_ymd_and_hms(2026, 12, 7, 3, 0, 0).unwrap()),
            public_ip: None,
        }))
    }
    async fn start_instances(&self, _instance_id: &str) -> Result<(), String> {
        Ok(())
    }
    async fn stop_instances(&self, instance_id: &str) -> Result<(), String> {
        self.stopped.borrow_mut().push(instance_id.to_string());
        Ok(())
    }
}
struct WdSsmStub {
    keep_alive: String,
}
impl WatchdogSsmApi for WdSsmStub {
    async fn get_parameter(&self, name: &str) -> Result<String, String> {
        if name.contains("keep-alive") {
            Ok(self.keep_alive.clone())
        } else {
            Err("ParameterNotFound".to_string())
        }
    }
}
#[derive(Default)]
struct WdSnsStub;
impl WatchdogSnsApi for WdSnsStub {
    async fn publish(
        &self,
        _topic_arn: &str,
        _subject: &str,
        _message: &str,
        _with_portal_entry: bool,
    ) -> Result<(), String> {
        Ok(())
    }
}

#[tokio::test]
async fn start_watchdog_daily_stop_and_stop_check_honor_keep_alive() {
    let env = WatchdogEnv {
        instance_id: "i-wave11".to_string(),
        alerts_topic_arn: "arn:aws:sns:ap-south-1:123456789012:alerts".to_string(),
        operator_portal_url: None,
        keep_alive_param: "/tickvault/prod/keep-alive-until".to_string(),
        holiday_stop_param: "/tickvault/prod/holiday-stop-date".to_string(),
        budget_stop_param: "/tickvault/prod/budget-stop-month".to_string(),
        owner_stop_param: "/tickvault-guard/prod/owner-stop-day".to_string(),
        drain_hold_param: "/tickvault/prod/drain-hold".to_string(),
        muhurat_sessions: String::new(),
    };
    let ec2 = WdEc2Stub::default();
    let ssm = WdSsmStub {
        keep_alive: "2026-12-07T20:00:00+05:30".to_string(),
    };
    let sns = WdSnsStub;

    let at_1630 = Utc.with_ymd_and_hms(2026, 12, 7, 11, 0, 0).unwrap(); // 16:30 IST
    let out_daily = start_watchdog::run_watchdog(
        &json!({"mode": "daily_stop"}),
        &env,
        &ec2,
        &ssm,
        &sns,
        at_1630,
    )
    .await
    .expect("daily_stop ok");
    assert_eq!(out_daily["skipped"], json!("keep_alive"));
    assert_eq!(out_daily["stopped"], json!(false));

    let at_1645 = Utc.with_ymd_and_hms(2026, 12, 7, 11, 15, 0).unwrap(); // 16:45 IST
    let out_check = start_watchdog::run_watchdog(
        &json!({"mode": "stop_check"}),
        &env,
        &ec2,
        &ssm,
        &sns,
        at_1645,
    )
    .await
    .expect("stop_check ok");
    assert_eq!(out_check["skipped"], json!("keep_alive"));
    assert_eq!(out_check["alerted"], json!(false));
    assert!(ec2.stopped.borrow().is_empty());
}

#[test]
fn operator_control_resp_sets_no_store_and_blocks_cancel_query() {
    let r = operator_control::resp(200, &json!({"ok": true}));
    assert_eq!(r["headers"]["cache-control"], json!("no-store"));
    assert!(!operator_control::is_safe_sql("SELECT cancel_query(9)"));
}
