//! Daily look at AWS's own budget stop (`aws_budgets_budget_action.stop_at_100`
//! in `budget.tf`), read by the daily money message (2026-12-24).
//!
//! In July 2026 both native actions sat in `EXECUTION_FAILURE` and nothing
//! reported it. The digest now reads the budget's actions once per run and
//! adds one line only when the stop is failed, missing or could not be read.
//! A working stop adds nothing. This is the second stop: the hourly
//! `hard_stop_guard` does not depend on it.
//!
//! Read-only (`budgets:DescribeBudgetActionsForBudget`, free), cold path.

use aws_sdk_budgets::types::{Action, ActionStatus, ActionType, NotificationType};
use tracing::{error, info, warn};

use crate::budget_spend::BudgetCoordinates;

/// The longest the money message waits for this read (across all pages).
const NATIVE_STOP_READ_TIMEOUT_SECS: u64 = 8;

/// Maximum `DescribeBudgetActionsForBudget` pages followed per read.
const MAX_BUDGET_ACTION_PAGES: usize = 10;

/// What the budget's action list says about AWS's own stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeStop {
    /// Present and not in a failed state.
    Ready,
    /// Present, but its last run, reversal or reset failed.
    Failed,
    /// The budget has no action that stops the server on actual spend.
    Missing,
    /// The read failed or timed out.
    Unknown,
}

/// Classify the budget's actions. The stop is an SSM-document action on
/// ACTUAL spend; one failed stop is enough to report.
pub fn native_stop_from_actions(actions: &[Action]) -> NativeStop {
    let mut found = NativeStop::Missing;
    for action in actions {
        if *action.action_type() != ActionType::Ssm
            || *action.notification_type() != NotificationType::Actual
        {
            continue;
        }
        if matches!(
            action.status(),
            ActionStatus::ExecutionFailure
                | ActionStatus::ReverseFailure
                | ActionStatus::ResetFailure
        ) {
            return NativeStop::Failed;
        }
        found = NativeStop::Ready;
    }
    found
}

/// The digest line for `stop`, or `None` when the stop is ready.
pub fn native_stop_note(stop: NativeStop) -> Option<&'static str> {
    match stop {
        NativeStop::Ready => None,
        NativeStop::Failed => Some(
            "⚠️ _AWS's own stop_: FAILED. Open AWS Budgets, Actions, and reset it. The hourly check still stops the server.",
        ),
        NativeStop::Missing => Some(
            "⚠️ _AWS's own stop_: MISSING. Re-run the infrastructure apply. The hourly check still stops the server.",
        ),
        NativeStop::Unknown => {
            Some("⚠️ _AWS's own stop_: could not be checked today. The hourly check still runs.")
        }
    }
}

/// Read the state of AWS's own stop, following `NextToken` pagination up to
/// [`MAX_BUDGET_ACTION_PAGES`] pages within [`NATIVE_STOP_READ_TIMEOUT_SECS`].
/// Never fails the caller: an error, timeout, or truncated non-failed listing
/// is logged and returns [`NativeStop::Unknown`].
pub async fn read_native_stop(
    client: &aws_sdk_budgets::Client,
    coords: &BudgetCoordinates,
) -> NativeStop {
    let read = tokio::time::timeout(
        std::time::Duration::from_secs(NATIVE_STOP_READ_TIMEOUT_SECS),
        async {
            let mut all_actions: Vec<Action> = Vec::new();
            let mut next_token: Option<String> = None;
            for _ in 0..MAX_BUDGET_ACTION_PAGES {
                let mut req = client
                    .describe_budget_actions_for_budget()
                    .account_id(&coords.account_id)
                    .budget_name(&coords.budget_name);
                if let Some(tok) = next_token {
                    req = req.next_token(tok);
                }
                let out = req.send().await?;
                all_actions.extend(out.actions);
                next_token = out.next_token.filter(|t| !t.is_empty());
                if next_token.is_none() {
                    break;
                }
            }
            Ok::<_, aws_sdk_budgets::error::SdkError<aws_sdk_budgets::operation::describe_budget_actions_for_budget::DescribeBudgetActionsForBudgetError>>((all_actions, next_token.is_some()))
        },
    )
    .await;
    let (actions, truncated) = match read {
        Ok(Ok(pair)) => pair,
        Ok(Err(e)) => {
            error!(
                code = "LAMBDA-AWS-01",
                error = %crate::clients::aws_error_text(&e),
                "budgets:DescribeBudgetActionsForBudget failed; AWS's own budget stop not checked"
            );
            return NativeStop::Unknown;
        }
        Err(_) => {
            error!(
                code = "LAMBDA-AWS-01",
                timeout_secs = NATIVE_STOP_READ_TIMEOUT_SECS,
                "budgets:DescribeBudgetActionsForBudget timed out; AWS's own budget stop not checked"
            );
            return NativeStop::Unknown;
        }
    };
    let stop = match native_stop_from_actions(&actions) {
        NativeStop::Failed => NativeStop::Failed,
        _ if truncated => {
            warn!(
                count = actions.len(),
                max_pages = MAX_BUDGET_ACTION_PAGES,
                "budgets:DescribeBudgetActionsForBudget truncated at page cap; treating native stop as Unknown"
            );
            NativeStop::Unknown
        }
        other => other,
    };
    let statuses: Vec<&str> = actions.iter().map(|a| a.status().as_str()).collect();
    info!(?stop, truncated, ?statuses, "AWS's own budget stop checked");
    stop
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{
        LoopbackResponse, json_error, loopback_sdk_config, recorded, start_loopback_aws,
    };

    fn action_json(kind: &str, notification: &str, status: &str) -> String {
        format!(
            r#"{{"ActionId":"a-1","BudgetName":"tv","NotificationType":"{notification}","ActionType":"{kind}","ActionThreshold":{{"ActionThresholdValue":100,"ActionThresholdType":"PERCENTAGE"}},"Definition":{{"SsmActionDefinition":{{"ActionSubType":"STOP_EC2_INSTANCES","Region":"ap-south-1","InstanceIds":["i-0loopback"]}}}},"ExecutionRoleArn":"arn:aws:iam::111:role/r","ApprovalModel":"AUTOMATIC","Status":"{status}","Subscribers":[]}}"#
        )
    }

    /// Reads through the real SDK against a loopback Budgets endpoint.
    async fn read_with(actions: Vec<String>) -> NativeStop {
        let body = format!(r#"{{"Actions":[{}]}}"#, actions.join(","));
        let (endpoint, requests) =
            start_loopback_aws(move |_| LoopbackResponse::json(200, body.clone())).await;
        let stop = read_native_stop(&client(&endpoint).await, &coords()).await;
        let seen = recorded(&requests);
        assert_eq!(seen.len(), 1);
        assert_eq!(
            seen[0].target,
            "AWSBudgetServiceGateway.DescribeBudgetActionsForBudget"
        );
        assert!(seen[0].body.contains("tv-prod-monthly"), "{}", seen[0].body);
        stop
    }

    async fn client(endpoint: &str) -> aws_sdk_budgets::Client {
        aws_sdk_budgets::Client::new(&loopback_sdk_config(endpoint).await)
    }

    fn coords() -> BudgetCoordinates {
        BudgetCoordinates {
            account_id: "123456789012".to_string(),
            budget_name: "tv-prod-monthly".to_string(),
        }
    }

    #[tokio::test]
    async fn test_read_native_stop_and_native_stop_from_actions_for_every_status() {
        for status in ["EXECUTION_FAILURE", "REVERSE_FAILURE", "RESET_FAILURE"] {
            let stop = read_with(vec![action_json("RUN_SSM_DOCUMENTS", "ACTUAL", status)]).await;
            assert_eq!(stop, NativeStop::Failed, "{status}");
        }
        for status in ["STANDBY", "PENDING", "EXECUTION_SUCCESS"] {
            let stop = read_with(vec![action_json("RUN_SSM_DOCUMENTS", "ACTUAL", status)]).await;
            assert_eq!(stop, NativeStop::Ready, "{status}");
        }
        // One failed stop beside a working one is still reported.
        let stop = read_with(vec![
            action_json("RUN_SSM_DOCUMENTS", "ACTUAL", "STANDBY"),
            action_json("RUN_SSM_DOCUMENTS", "ACTUAL", "EXECUTION_FAILURE"),
        ])
        .await;
        assert_eq!(stop, NativeStop::Failed);
    }

    #[tokio::test]
    async fn test_no_stop_action_reads_missing() {
        assert_eq!(read_with(Vec::new()).await, NativeStop::Missing);
        // A forecast action, or one that only attaches a policy, stops nothing.
        let others = vec![
            action_json("RUN_SSM_DOCUMENTS", "FORECASTED", "STANDBY"),
            action_json("APPLY_IAM_POLICY", "ACTUAL", "STANDBY"),
        ];
        assert_eq!(read_with(others).await, NativeStop::Missing);
    }

    #[tokio::test]
    async fn test_a_refused_read_is_unknown_never_ready() {
        let (endpoint, _) =
            start_loopback_aws(|_| json_error("AccessDeniedException", "not authorized")).await;
        let stop = read_native_stop(&client(&endpoint).await, &coords()).await;
        assert_eq!(stop, NativeStop::Unknown);
    }

    #[test]
    fn test_native_stop_note_is_silent_only_when_ready() {
        assert_eq!(native_stop_note(NativeStop::Ready), None);
        for (stop, word) in [
            (NativeStop::Failed, "FAILED"),
            (NativeStop::Missing, "MISSING"),
            (NativeStop::Unknown, "could not be checked"),
        ] {
            let note = native_stop_note(stop).expect("a line");
            assert!(note.contains(word), "{note}");
        }
    }

    #[tokio::test]
    async fn test_read_native_stop_follows_next_token_and_caps_at_max_pages() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        // 1. Multi-page listing: page 1 has a STANDBY action + NextToken, page 2
        // has EXECUTION_FAILURE -> returns Failed after 2 calls.
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_cb = Arc::clone(&calls);
        let (endpoint, requests) = start_loopback_aws(move |req| {
            let n = calls_cb.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                let body = format!(
                    r#"{{"Actions":[{}],"NextToken":"page-2"}}"#,
                    action_json("RUN_SSM_DOCUMENTS", "ACTUAL", "STANDBY")
                );
                LoopbackResponse::json(200, body)
            } else {
                assert!(
                    req.body.contains("page-2"),
                    "second request must forward NextToken: {}",
                    req.body
                );
                let body = format!(
                    r#"{{"Actions":[{}]}}"#,
                    action_json("RUN_SSM_DOCUMENTS", "ACTUAL", "EXECUTION_FAILURE")
                );
                LoopbackResponse::json(200, body)
            }
        })
        .await;
        let stop = read_native_stop(&client(&endpoint).await, &coords()).await;
        assert_eq!(stop, NativeStop::Failed);
        assert_eq!(recorded(&requests).len(), 2);

        // 2. Infinite NextToken with only STANDBY actions stops at
        // MAX_BUDGET_ACTION_PAGES (10) and fails safe to Unknown.
        let cap_calls = Arc::new(AtomicUsize::new(0));
        let cap_cb = Arc::clone(&cap_calls);
        let (endpoint_cap, requests_cap) = start_loopback_aws(move |_| {
            let n = cap_cb.fetch_add(1, Ordering::SeqCst);
            let body = format!(
                r#"{{"Actions":[{}],"NextToken":"tok-{}"}}"#,
                action_json("RUN_SSM_DOCUMENTS", "ACTUAL", "STANDBY"),
                n + 1
            );
            LoopbackResponse::json(200, body)
        })
        .await;
        let stop_cap = read_native_stop(&client(&endpoint_cap).await, &coords()).await;
        assert_eq!(stop_cap, NativeStop::Unknown);
        assert_eq!(recorded(&requests_cap).len(), MAX_BUDGET_ACTION_PAGES);
    }
}
