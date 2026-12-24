//! Keeps trying the strict notifier start for a few minutes (2026-12-24).
//!
//! `initialize_strict` reads the Telegram credentials from the AWS secrets
//! store once and refuses the boot when it cannot. The process then exits and
//! systemd starts it again seconds later, so an outage of about a minute used
//! up the unit's five starts of the hour and left the app stopped after the
//! outage was over. The rule is unchanged (the app never runs deaf); only one
//! start is now worth several minutes of trying instead of a few seconds.
//!
//! Cold path: once per boot.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use tickvault_common::config::NotificationConfig;
use tokio::time::Instant;
use tracing::warn;

use super::service::NotificationService;

/// How long one start keeps trying. Five starts of this length cover an
/// outage of about a quarter of an hour, one autopilot round.
const STRICT_INIT_RETRY_BUDGET_SECS: u64 = 180;

/// Wait before the second try; doubled after every failed one.
const STRICT_INIT_BACKOFF_INITIAL_SECS: u64 = 2;

/// Longest wait between two tries.
const STRICT_INIT_BACKOFF_CAP_SECS: u64 = 30;

impl NotificationService {
    /// [`Self::initialize_strict`], tried again while it refuses, for up to
    /// [`STRICT_INIT_RETRY_BUDGET_SECS`]. The dev/test override returns at
    /// once, as before.
    ///
    /// # Errors
    ///
    /// The last refusal, when the budget is spent.
    // TEST-EXEMPT: reads AWS; `retry_within` is tested below
    pub async fn initialize_strict_with_retry(
        config: &NotificationConfig,
    ) -> Result<Arc<Self>, String> {
        retry_within(Duration::from_secs(STRICT_INIT_RETRY_BUDGET_SECS), || {
            Self::initialize_strict(config)
        })
        .await
    }
}

/// Runs `attempt` until it succeeds or the next wait would pass `budget`.
async fn retry_within<T, F, Fut>(budget: Duration, mut attempt: F) -> Result<T, String>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, String>>,
{
    let started = Instant::now();
    let cap = Duration::from_secs(STRICT_INIT_BACKOFF_CAP_SECS);
    let mut wait = Duration::from_secs(STRICT_INIT_BACKOFF_INITIAL_SECS);
    loop {
        let reason = match attempt().await {
            Ok(ready) => return Ok(ready),
            Err(reason) => reason,
        };
        if started.elapsed().saturating_add(wait) > budget {
            return Err(reason);
        }
        warn!(
            retry_in_secs = wait.as_secs(),
            waited_secs = started.elapsed().as_secs(),
            budget_secs = budget.as_secs(),
            reason = %reason,
            "notification: the strict start was refused; trying again before refusing the boot"
        );
        tokio::time::sleep(wait).await;
        wait = wait.saturating_mul(2).min(cap);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[tokio::test(start_paused = true)]
    async fn test_regression_initialize_strict_with_retry_outlives_a_two_minute_outage() {
        let started = Instant::now();
        let tries = Cell::new(0_u32);
        let result = retry_within(Duration::from_secs(STRICT_INIT_RETRY_BUDGET_SECS), || {
            tries.set(tries.get() + 1);
            let up = started.elapsed() >= Duration::from_secs(120);
            async move {
                if up {
                    Ok("ready")
                } else {
                    Err("down".to_string())
                }
            }
        })
        .await;
        assert_eq!(result, Ok("ready"));
        assert!(tries.get() > 5, "one start, many tries: {}", tries.get());
    }

    #[tokio::test(start_paused = true)]
    async fn test_a_lasting_outage_still_refuses_the_boot_inside_the_budget() {
        let started = Instant::now();
        let budget = Duration::from_secs(STRICT_INIT_RETRY_BUDGET_SECS);
        let result: Result<(), String> =
            retry_within(budget, || async { Err("down".to_string()) }).await;
        assert_eq!(result, Err("down".to_string()));
        assert!(started.elapsed() <= budget);
        assert!(started.elapsed() + Duration::from_secs(60) > budget);
    }

    #[tokio::test(start_paused = true)]
    async fn test_a_first_success_waits_for_nothing() {
        let started = Instant::now();
        let result = retry_within(Duration::from_secs(1), || async { Ok::<_, String>(7) }).await;
        assert_eq!(result, Ok(7));
        assert_eq!(started.elapsed(), Duration::ZERO);
    }
}
