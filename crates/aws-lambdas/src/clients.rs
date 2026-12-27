//! AWS SDK client construction helpers (thin, uncovered-by-design).
//!
//! These build real AWS clients from the Lambda execution-role environment —
//! exercised only in a live Lambda invoke (UNPROVEN until deploy; the pure
//! logic they feed is what the unit tests cover).

use std::time::Duration;

use aws_config::{BehaviorVersion, Region, SdkConfig};

/// Connect timeout for AWS SDK calls from operational Lambdas (`PR26`).
pub const AWS_CONNECT_TIMEOUT_SECS: u64 = 5;
/// Per-attempt timeout for AWS SDK calls from operational Lambdas (`PR26`).
pub const AWS_OPERATION_ATTEMPT_TIMEOUT_SECS: u64 = 10;
/// Total operation timeout for AWS SDK calls from operational Lambdas (`PR26`).
pub const AWS_OPERATION_TIMEOUT_SECS: u64 = 20;
/// Per-attempt timeout for Lambda-to-Lambda relay invokes (`qdb_console_front -> qdb_console_proxy`:
/// 12s QuestDB upstream / 26s back ceiling / 29s front ceiling).
pub const LAMBDA_INVOKE_ATTEMPT_TIMEOUT_SECS: u64 = 27;
/// Total operation timeout for Lambda-to-Lambda relay invokes (single attempt,
/// strictly under the 29s front Lambda timeout).
pub const LAMBDA_INVOKE_OPERATION_TIMEOUT_SECS: u64 = 27;
/// Maximum total attempts for SSM SDK calls (bounded retry on transient 5xx/throttling).
pub const SSM_MAX_ATTEMPTS: u32 = 2;

/// Bounded AWS SDK timeout configuration attached to Lambda clients so no
/// single AWS call can stall an invocation until SIGKILL.
#[must_use]
pub fn default_timeout_config() -> aws_config::timeout::TimeoutConfig {
    aws_config::timeout::TimeoutConfig::builder()
        .connect_timeout(Duration::from_secs(AWS_CONNECT_TIMEOUT_SECS))
        .operation_attempt_timeout(Duration::from_secs(AWS_OPERATION_ATTEMPT_TIMEOUT_SECS))
        .operation_timeout(Duration::from_secs(AWS_OPERATION_TIMEOUT_SECS))
        .build()
}

/// Dedicated timeout configuration for Lambda-to-Lambda relay invokes
/// (`qdb_console_front -> qdb_console_proxy`), exceeding the 26s back ceiling
/// while staying strictly below the 29s front Lambda timeout.
#[must_use]
pub fn lambda_invoke_timeout_config() -> aws_config::timeout::TimeoutConfig {
    aws_config::timeout::TimeoutConfig::builder()
        .connect_timeout(Duration::from_secs(AWS_CONNECT_TIMEOUT_SECS))
        .operation_attempt_timeout(Duration::from_secs(LAMBDA_INVOKE_ATTEMPT_TIMEOUT_SECS))
        .operation_timeout(Duration::from_secs(LAMBDA_INVOKE_OPERATION_TIMEOUT_SECS))
        .build()
}

/// Preserves an explicit `TimeoutConfig` on `config` or falls back to
/// [`default_timeout_config`] so custom `SdkConfig`s still enforce bounded timeouts.
fn timeout_or_default(config: &SdkConfig) -> aws_config::timeout::TimeoutConfig {
    config
        .timeout_config()
        .cloned()
        .unwrap_or_else(default_timeout_config)
}

/// Load the default SDK config (region/credentials from the Lambda env) with
/// bounded timeouts attached.
pub async fn sdk_config() -> SdkConfig {
    aws_config::defaults(BehaviorVersion::latest())
        .timeout_config(default_timeout_config())
        .load()
        .await
}

/// An AWS call's error with every cause behind it, so the AWS error code and
/// message are in the text: `SdkError`'s own `Display` is only "service
/// error" (2026-12-24). Causes are written with `Display`, never `Debug`: a
/// `Debug` SDK error prints the raw reply, which for a decrypted parameter
/// read could hold the secret.
pub fn aws_error_text(error: &(dyn std::error::Error + 'static)) -> String {
    let mut text = error.to_string();
    let mut cause = error.source();
    while let Some(current) = cause {
        let part = current.to_string();
        if !part.is_empty() && !text.ends_with(&part) {
            text.push_str(": ");
            text.push_str(&part);
        }
        cause = current.source();
    }
    crate::dhan_token_minter::sanitize_error_text(&text)
}

/// AWS Budgets is served from us-east-1 only (`budgets.amazonaws.com`).
/// 2026-10-22 (plan item 63, Quote 37): replaces the Cost Explorer client
/// (also us-east-1 only), so the month-to-date spend lookups are free.
pub async fn budgets_us_east_1() -> aws_sdk_budgets::Client {
    let base = aws_config::defaults(BehaviorVersion::latest())
        .region(Region::new("us-east-1"))
        .timeout_config(default_timeout_config())
        .load()
        .await;
    aws_sdk_budgets::Client::new(&base)
}

/// Cost Explorer is served from us-east-1 only (`ce.us-east-1.amazonaws.com`).
/// 2026-11-11 (noise lock §2.18): used by the daily AWS waste check for its
/// ONE month-to-date `GetCostAndUsage` grouped by service; nothing else
/// calls Cost Explorer.
// TEST-EXEMPT: live config load; the client it returns is built by cost_explorer_from, which is tested.
pub async fn cost_explorer_us_east_1() -> aws_sdk_costexplorer::Client {
    let base = aws_config::defaults(BehaviorVersion::latest())
        .region(Region::new("us-east-1"))
        .timeout_config(default_timeout_config())
        .load()
        .await;
    cost_explorer_from(&base)
}

/// A Cost Explorer client with SDK retries switched OFF (one attempt) and
/// bounded timeouts attached. Every `GetCostAndUsage` request is billed
/// ($0.01), and noise lock §2.18 allows ONE per run: the SDK's default
/// standard retry would send up to three requests on a throttle or a 5xx.
pub fn cost_explorer_from(base: &SdkConfig) -> aws_sdk_costexplorer::Client {
    let conf = aws_sdk_costexplorer::config::Builder::from(base)
        .timeout_config(timeout_or_default(base))
        .retry_config(aws_config::retry::RetryConfig::disabled())
        .build();
    aws_sdk_costexplorer::Client::from_conf(conf)
}

pub fn sns(config: &SdkConfig) -> aws_sdk_sns::Client {
    let conf = aws_sdk_sns::config::Builder::from(config)
        .timeout_config(timeout_or_default(config))
        .build();
    aws_sdk_sns::Client::from_conf(conf)
}

/// An SNS client with SDK retries switched OFF (one attempt), for the daily
/// AWS waste check (noise lock §2.18: at most one message a day, never a
/// repeat). `sns:Publish` on a standard topic is not idempotent: with the
/// default standard retry, a publish SNS accepted but whose reply was lost
/// is sent again and the owner gets the same message twice.
pub fn sns_single_attempt(base: &SdkConfig) -> aws_sdk_sns::Client {
    let conf = aws_sdk_sns::config::Builder::from(base)
        .timeout_config(timeout_or_default(base))
        .retry_config(aws_config::retry::RetryConfig::disabled())
        .build();
    aws_sdk_sns::Client::from_conf(conf)
}

pub fn ec2(config: &SdkConfig) -> aws_sdk_ec2::Client {
    let conf = aws_sdk_ec2::config::Builder::from(config)
        .timeout_config(timeout_or_default(config))
        .build();
    aws_sdk_ec2::Client::from_conf(conf)
}

/// SSM client with bounded retry ([`SSM_MAX_ATTEMPTS`] = 2) so transient
/// throttles/5xx recover cleanly without risking a long retry storm.
pub fn ssm(config: &SdkConfig) -> aws_sdk_ssm::Client {
    let conf = aws_sdk_ssm::config::Builder::from(config)
        .timeout_config(timeout_or_default(config))
        .retry_config(
            aws_config::retry::RetryConfig::standard().with_max_attempts(SSM_MAX_ATTEMPTS),
        )
        .build();
    aws_sdk_ssm::Client::from_conf(conf)
}

pub fn cloudwatch(config: &SdkConfig) -> aws_sdk_cloudwatch::Client {
    let conf = aws_sdk_cloudwatch::config::Builder::from(config)
        .timeout_config(timeout_or_default(config))
        .build();
    aws_sdk_cloudwatch::Client::from_conf(conf)
}

/// Lambda invoke client — the console FRONT's only AWS call surface
/// (legacy parity: `boto3.client("lambda")` invoking the back relay).
/// Uses `RetryConfig::disabled()` and [`lambda_invoke_timeout_config`] (27s) so
/// `qdb_console_front -> qdb_console_proxy` (12s upstream / 26s back ceiling /
/// 29s front ceiling) neither aborts at 10s nor double-executes queries.
pub fn lambda(config: &SdkConfig) -> aws_sdk_lambda::Client {
    let conf = aws_sdk_lambda::config::Builder::from(config)
        .retry_config(aws_config::retry::RetryConfig::disabled())
        .timeout_config(lambda_invoke_timeout_config())
        .build();
    aws_sdk_lambda::Client::from_conf(conf)
}

pub fn eventbridge(config: &SdkConfig) -> aws_sdk_eventbridge::Client {
    let conf = aws_sdk_eventbridge::config::Builder::from(config)
        .timeout_config(timeout_or_default(config))
        .build();
    aws_sdk_eventbridge::Client::from_conf(conf)
}

/// S3 client — the operator-control Lambda's read of the published movers
/// universe (plan PR MV, one GetObject on one key).
pub fn s3(config: &SdkConfig) -> aws_sdk_s3::Client {
    let conf = aws_sdk_s3::config::Builder::from(config)
        .timeout_config(timeout_or_default(config))
        .build();
    aws_sdk_s3::Client::from_conf(conf)
}

/// An S3 client with SDK retries switched OFF (one attempt), for the waste
/// check's create-only day claims. With retries on, a claim that S3 created
/// but whose reply was lost is retried, the retry gets 412, and the run would
/// read its own claim as "another run already claimed today".
pub fn s3_single_attempt(base: &SdkConfig) -> aws_sdk_s3::Client {
    let conf = aws_sdk_s3::config::Builder::from(base)
        .timeout_config(timeout_or_default(base))
        .retry_config(aws_config::retry::RetryConfig::disabled())
        .build();
    aws_sdk_s3::Client::from_conf(conf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_s3_client_builds_from_a_static_config_without_network() {
        let config = SdkConfig::builder()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::new("ap-south-1"))
            .build();
        let client = s3(&config);
        assert_eq!(
            client.config().region().map(|r| r.as_ref()),
            Some("ap-south-1")
        );
    }

    #[test]
    fn test_cost_explorer_from_makes_exactly_one_attempt() {
        // A base config that retries (standard mode, 3 attempts): the waste
        // check may still send only one billed request per run.
        let config = SdkConfig::builder()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::new("us-east-1"))
            .retry_config(aws_config::retry::RetryConfig::standard().with_max_attempts(3))
            .build();
        let client = cost_explorer_from(&config);
        assert_eq!(
            client.config().retry_config().map(|r| r.max_attempts()),
            Some(1)
        );
        assert_eq!(
            client.config().region().map(|r| r.as_ref()),
            Some("us-east-1")
        );
    }

    /// 2026-12-24: "service error" alone was logged; the AWS reason was lost.
    #[tokio::test]
    async fn test_aws_error_text_names_the_aws_refusal() {
        use crate::test_support::{Fleet, loopback_sdk_config, start_fleet};
        let (endpoint, _) = start_fleet(Fleet {
            fail: vec!["StopInstances", "Publish", "AmazonSSM.GetParameter"],
            ..Fleet::default()
        })
        .await;
        let config = loopback_sdk_config(&endpoint).await;
        let stop = ec2(&config)
            .stop_instances()
            .instance_ids("i-0loopback")
            .send()
            .await
            .expect_err("refused");
        assert_eq!(stop.to_string(), "service error");
        let text = aws_error_text(&stop);
        assert!(text.contains("UnauthorizedOperation"), "{text}");
        assert!(text.contains("loopback refusal"), "{text}");
        let publish = sns(&config)
            .publish()
            .topic_arn("arn:aws:sns:ap-south-1:111:t")
            .message("m")
            .send()
            .await
            .expect_err("refused");
        let text = aws_error_text(&publish);
        assert!(text.contains("loopback refusal"), "{text}");
        let read = ssm(&config)
            .get_parameter()
            .name("/x")
            .send()
            .await
            .expect_err("refused");
        let text = aws_error_text(&read);
        assert!(text.contains("AccessDeniedException"), "{text}");
        assert!(text.contains("loopback refusal"), "{text}");
    }

    #[test]
    fn test_aws_error_text_of_an_error_with_no_cause_is_its_own_text() {
        assert_eq!(aws_error_text(&std::io::Error::other("plain")), "plain");
    }

    fn retrying_base() -> SdkConfig {
        SdkConfig::builder()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::new("ap-south-1"))
            .retry_config(aws_config::retry::RetryConfig::standard().with_max_attempts(3))
            .build()
    }

    #[test]
    fn test_sns_single_attempt_makes_exactly_one_attempt() {
        let base = retrying_base();
        // The plain client keeps the base's 3 attempts: that is the repeat
        // the waste check must not risk.
        assert_eq!(
            sns(&base).config().retry_config().map(|r| r.max_attempts()),
            Some(3)
        );
        let client = sns_single_attempt(&base);
        assert_eq!(
            client.config().retry_config().map(|r| r.max_attempts()),
            Some(1)
        );
        assert_eq!(
            client.config().region().map(|r| r.as_ref()),
            Some("ap-south-1")
        );
    }

    #[test]
    fn test_s3_single_attempt_makes_exactly_one_attempt() {
        let base = retrying_base();
        assert_eq!(
            s3(&base).config().retry_config().map(|r| r.max_attempts()),
            Some(3)
        );
        let client = s3_single_attempt(&base);
        assert_eq!(
            client.config().retry_config().map(|r| r.max_attempts()),
            Some(1)
        );
        assert_eq!(
            client.config().region().map(|r| r.as_ref()),
            Some("ap-south-1")
        );
    }

    #[test]
    fn test_cloudwatch_client_uses_config_region() {
        let base = retrying_base();
        let client = cloudwatch(&base);
        assert_eq!(
            client.config().region().map(|r| r.as_ref()),
            Some("ap-south-1")
        );
    }

    #[test]
    fn test_eventbridge_client_uses_config_region() {
        let base = retrying_base();
        let client = eventbridge(&base);
        assert_eq!(
            client.config().region().map(|r| r.as_ref()),
            Some("ap-south-1")
        );
    }

    #[tokio::test]
    async fn test_budgets_us_east_1_pins_us_east_1_region() {
        let client = budgets_us_east_1().await;
        assert_eq!(
            client.config().region().map(|r| r.as_ref()),
            Some("us-east-1")
        );
        let tc = client
            .config()
            .timeout_config()
            .expect("budgets client must carry bounded TimeoutConfig");
        assert_eq!(
            tc.connect_timeout(),
            Some(Duration::from_secs(AWS_CONNECT_TIMEOUT_SECS))
        );
        assert_eq!(
            tc.operation_attempt_timeout(),
            Some(Duration::from_secs(AWS_OPERATION_ATTEMPT_TIMEOUT_SECS))
        );
        assert_eq!(
            tc.operation_timeout(),
            Some(Duration::from_secs(AWS_OPERATION_TIMEOUT_SECS))
        );
    }

    #[tokio::test]
    async fn test_sdk_config_loads_default_config() {
        let cfg = sdk_config().await;
        assert!(cfg.behavior_version().is_some());
        let tc = cfg
            .timeout_config()
            .expect("sdk_config must carry bounded TimeoutConfig");
        assert_eq!(
            tc.connect_timeout(),
            Some(Duration::from_secs(AWS_CONNECT_TIMEOUT_SECS))
        );
        assert_eq!(
            tc.operation_attempt_timeout(),
            Some(Duration::from_secs(AWS_OPERATION_ATTEMPT_TIMEOUT_SECS))
        );
        assert_eq!(
            tc.operation_timeout(),
            Some(Duration::from_secs(AWS_OPERATION_TIMEOUT_SECS))
        );
    }

    #[test]
    fn test_default_timeout_config_and_ssm_bounded_retry() {
        let tc = default_timeout_config();
        assert_eq!(tc.connect_timeout(), Some(Duration::from_secs(5)));
        assert_eq!(
            tc.operation_attempt_timeout(),
            Some(Duration::from_secs(10))
        );
        assert_eq!(tc.operation_timeout(), Some(Duration::from_secs(20)));

        let base = retrying_base();
        let ssm_client = ssm(&base);
        assert_eq!(
            ssm_client.config().retry_config().map(|r| r.max_attempts()),
            Some(SSM_MAX_ATTEMPTS),
            "ssm client must enforce bounded retry (2 attempts)"
        );

        let ce_client = cost_explorer_from(&base);
        let ce_tc = ce_client
            .config()
            .timeout_config()
            .expect("cost_explorer_from must attach TimeoutConfig");
        assert_eq!(
            ce_tc.operation_timeout(),
            Some(Duration::from_secs(AWS_OPERATION_TIMEOUT_SECS))
        );
    }

    #[tokio::test]
    async fn test_lambda_client_uses_single_attempt_and_27s_relay_timeout() {
        let base_retrying = retrying_base();
        let live_cfg = sdk_config().await;
        let expected_tc = lambda_invoke_timeout_config();
        assert_eq!(
            expected_tc.connect_timeout(),
            Some(Duration::from_secs(AWS_CONNECT_TIMEOUT_SECS))
        );
        assert_eq!(
            expected_tc.operation_attempt_timeout(),
            Some(Duration::from_secs(LAMBDA_INVOKE_ATTEMPT_TIMEOUT_SECS))
        );
        assert_eq!(
            expected_tc.operation_timeout(),
            Some(Duration::from_secs(LAMBDA_INVOKE_OPERATION_TIMEOUT_SECS))
        );

        for cfg in [&base_retrying, &live_cfg] {
            let client = lambda(cfg);
            assert_eq!(
                client.config().retry_config().map(|r| r.max_attempts()),
                Some(1),
                "lambda invoke client must disable retries to avoid double-executing queries"
            );
            let tc = client
                .config()
                .timeout_config()
                .expect("lambda client must carry dedicated TimeoutConfig");
            assert_eq!(
                tc.connect_timeout(),
                Some(Duration::from_secs(AWS_CONNECT_TIMEOUT_SECS))
            );
            assert_eq!(
                tc.operation_attempt_timeout(),
                Some(Duration::from_secs(LAMBDA_INVOKE_ATTEMPT_TIMEOUT_SECS))
            );
            assert_eq!(
                tc.operation_timeout(),
                Some(Duration::from_secs(LAMBDA_INVOKE_OPERATION_TIMEOUT_SECS))
            );
        }
    }

    #[test]
    fn test_all_sdk_config_builders_apply_bounded_timeout_fallback_and_preserve_custom() {
        // Custom SdkConfig with NO TimeoutConfig must still get default_timeout_config().
        let bare = retrying_base();
        assert!(bare.timeout_config().is_none());
        let expected_default = default_timeout_config();

        assert_eq!(
            sns(&bare).config().timeout_config(),
            Some(&expected_default)
        );
        assert_eq!(
            sns_single_attempt(&bare).config().timeout_config(),
            Some(&expected_default)
        );
        assert_eq!(
            ec2(&bare).config().timeout_config(),
            Some(&expected_default)
        );
        assert_eq!(
            ssm(&bare).config().timeout_config(),
            Some(&expected_default)
        );
        assert_eq!(
            cloudwatch(&bare).config().timeout_config(),
            Some(&expected_default)
        );
        assert_eq!(
            eventbridge(&bare).config().timeout_config(),
            Some(&expected_default)
        );
        assert_eq!(s3(&bare).config().timeout_config(), Some(&expected_default));
        assert_eq!(
            s3_single_attempt(&bare).config().timeout_config(),
            Some(&expected_default)
        );
        assert_eq!(
            cost_explorer_from(&bare).config().timeout_config(),
            Some(&expected_default)
        );

        // Explicit TimeoutConfig on a custom SdkConfig must be preserved by non-lambda builders.
        let custom_tc = aws_config::timeout::TimeoutConfig::builder()
            .connect_timeout(Duration::from_secs(3))
            .operation_attempt_timeout(Duration::from_secs(7))
            .operation_timeout(Duration::from_secs(14))
            .build();
        let with_custom = SdkConfig::builder()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::new("ap-south-1"))
            .timeout_config(custom_tc.clone())
            .build();
        assert_eq!(
            ssm(&with_custom).config().timeout_config(),
            Some(&custom_tc)
        );
        assert_eq!(
            sns_single_attempt(&with_custom).config().timeout_config(),
            Some(&custom_tc)
        );
        assert_eq!(
            s3_single_attempt(&with_custom).config().timeout_config(),
            Some(&custom_tc)
        );
        assert_eq!(
            cost_explorer_from(&with_custom).config().timeout_config(),
            Some(&custom_tc)
        );
    }

    #[test]
    fn test_lambda_invoke_timeout_config_matches_relay_bounds() {
        let tc = lambda_invoke_timeout_config();
        assert_eq!(
            tc.connect_timeout(),
            Some(Duration::from_secs(AWS_CONNECT_TIMEOUT_SECS))
        );
        assert_eq!(
            tc.operation_attempt_timeout(),
            Some(Duration::from_secs(LAMBDA_INVOKE_ATTEMPT_TIMEOUT_SECS))
        );
        assert_eq!(
            tc.operation_timeout(),
            Some(Duration::from_secs(LAMBDA_INVOKE_OPERATION_TIMEOUT_SECS))
        );
    }
}
