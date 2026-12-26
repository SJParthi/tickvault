//! Re-send one alert inside the same invocation while Telegram answers 429 or
//! 5xx, or cannot be reached. Cold path: one Lambda, one alert at a time.
//!
//! Before this, each of the three asynchronous attempts AWS makes (at 0, about
//! 1 and about 3 minutes) posted once, so an outage of a few minutes dropped
//! the page from Telegram for good, and one failed message in a batch where
//! another arrived was never tried again. Now each attempt keeps trying for
//! [`RESEND_WINDOW_SECS`], about 6 minutes in all.
//!
//! Honest limits: a longer outage still ends with the page only on the topic's
//! other subscriptions (email, SMS); there is no dead-letter queue. A send that
//! timed out after Telegram accepted it is sent twice: a repeated page is
//! better than a missing one.
use serde_json::Value;
use std::future::Future;
use std::time::Duration;
use tokio::time::Instant;
use tracing::warn;

type Reply = Result<(u16, String), String>;

/// One invocation's time for re-sends, shared by its whole batch. The
/// function's timeout (90 s, telegram-webhook-lambda.tf) must stay above this
/// plus the last posts.
pub(super) const RESEND_WINDOW_SECS: u64 = 60;

/// Hard invocation-wide send deadline (seconds) from `handle()` start, leaving
/// 10s headroom inside the 90s Lambda timeout (`telegram-webhook-lambda.tf`) so
/// `nothing_was_delivered()` and `commit_confirmed_deliveries()` always run even
/// during Telegram outages with multi-message SNS batches.
pub(super) const INVOCATION_SEND_DEADLINE_SECS: u64 = 80;

const FIRST_WAIT_SECS: u64 = 2;
const MAX_WAIT_SECS: u64 = 16;

/// When the last re-send of this invocation may start, anchored at `started_at`.
pub(super) fn resend_deadline_from(started_at: Instant) -> Instant {
    started_at + Duration::from_secs(RESEND_WINDOW_SECS)
}

/// Hard send deadline for the entire invocation, anchored at `started_at`.
pub(super) fn invocation_send_deadline_from(started_at: Instant) -> Instant {
    started_at + Duration::from_secs(INVOCATION_SEND_DEADLINE_SECS)
}

/// When the last re-send of this invocation may start.
#[cfg(test)]
pub(super) fn resend_deadline() -> Instant {
    resend_deadline_from(Instant::now())
}

/// Hard send deadline for the entire invocation.
#[cfg(test)]
pub(super) fn invocation_send_deadline() -> Instant {
    invocation_send_deadline_from(Instant::now())
}

/// Whether another try can help: a rate limit, a Telegram fault, or no answer.
/// Any other status (a bad token, a refused chat) says the same every time.
fn can_be_resent(reply: &Reply) -> bool {
    match reply {
        Ok((status, _)) => *status == 429 || (500..600).contains(status),
        Err(_) => true,
    }
}

/// The wait Telegram asks for in a 429 body.
fn retry_after_secs(reply: &Reply) -> Option<u64> {
    let Ok((429, body)) = reply else {
        return None;
    };
    let body: Value = serde_json::from_str(body).ok()?;
    body.get("parameters")?.get("retry_after")?.as_u64()
}

/// Post until Telegram accepts, refuses for good, or `retry_deadline` /
/// `send_deadline` leaves no room for another attempt. Checks `send_deadline`
/// BEFORE issuing every `post()` and caps in-flight `post()` futures to the
/// remaining budget before `send_deadline`. Returns the last answer.
pub(super) async fn post_until_accepted<F, Fut>(
    retry_deadline: Instant,
    send_deadline: Instant,
    mut post: F,
) -> Reply
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Reply>,
{
    let mut backoff_secs = FIRST_WAIT_SECS;
    loop {
        let remaining_send = send_deadline.saturating_duration_since(Instant::now());
        if remaining_send.is_zero() {
            return Err("invocation send deadline exhausted before Telegram POST".to_string());
        }
        let reply = match tokio::time::timeout(remaining_send, post()).await {
            Ok(reply) => reply,
            Err(_) => {
                return Err("invocation send deadline exhausted during Telegram POST".to_string());
            }
        };
        if !can_be_resent(&reply) {
            return reply;
        }
        let wait_secs = retry_after_secs(&reply).unwrap_or(backoff_secs).max(1);
        let wait = Duration::from_secs(wait_secs);
        let now = Instant::now();
        let left_retry = retry_deadline.saturating_duration_since(now);
        let left_send = send_deadline.saturating_duration_since(now);
        if wait > left_retry || wait >= left_send {
            return reply;
        }
        warn!(
            wait_secs,
            http_status = reply.as_ref().ok().map(|(status, _)| *status),
            "Telegram did not take the message; sending it again after the wait"
        );
        tokio::time::sleep(wait).await; // APPROVED: cold Lambda path, bounded by the deadline
        backoff_secs = backoff_secs.saturating_mul(2).min(MAX_WAIT_SECS);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// Plays `replies` in order (the last one repeats). Returns the final
    /// answer, the number of posts and the seconds spent.
    async fn play(replies: &[Reply]) -> (Reply, usize, u64) {
        let sent = RefCell::new(0_usize);
        let started = Instant::now();
        let last = post_until_accepted(resend_deadline(), invocation_send_deadline(), || {
            let mut count = sent.borrow_mut();
            let reply = replies[(*count).min(replies.len() - 1)].clone();
            *count += 1;
            async move { reply }
        })
        .await;
        let posts = *sent.borrow();
        (last, posts, started.elapsed().as_secs())
    }

    fn answer(status: u16) -> Reply {
        Ok((status, String::new()))
    }

    #[tokio::test(start_paused = true)]
    async fn test_regression_post_until_accepted_delivers_after_a_short_telegram_fault() {
        for fault in [answer(500), answer(502), Err("connect".to_string())] {
            let (last, posts, secs) = play(&[fault.clone(), fault, answer(200)]).await;
            assert_eq!((last, posts, secs), (answer(200), 3, 6));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn test_retry_after_secs_is_the_wait_telegram_asked_for() {
        let limited = |secs: u64| -> Reply {
            Ok((
                429,
                format!(r#"{{"ok":false,"parameters":{{"retry_after":{secs}}}}}"#),
            ))
        };
        assert_eq!(play(&[limited(25), answer(200)]).await.2, 25);
        assert_eq!(play(&[limited(0), answer(200)]).await.2, 1);
        // A 429 with no readable wait uses the ordinary back-off.
        assert_eq!(play(&[answer(429), answer(200)]).await.2, 2);
        // A wait past the window is left to the next attempt AWS makes.
        let (last, posts, secs) = play(&[limited(61), answer(200)]).await;
        assert_eq!((last, posts, secs), (limited(61), 1, 0));
    }

    #[tokio::test(start_paused = true)]
    async fn test_can_be_resent_stops_at_a_final_refusal_and_at_the_deadline() {
        for refused in [400, 401, 403, 404] {
            assert_eq!(play(&[answer(refused)]).await, (answer(refused), 1, 0));
        }
        // 2 + 4 + 8 + 16 + 16 = 46 s of waits; the next 16 s would pass 60 s.
        assert_eq!(play(&[answer(503)]).await, (answer(503), 6, 46));
    }

    #[tokio::test(start_paused = true)]
    async fn test_wave44_post_until_accepted_enforces_send_deadline_before_and_during_post() {
        // 1. Exhausted send_deadline must return immediately WITHOUT issuing post().
        let calls = RefCell::new(0_usize);
        let now = Instant::now();
        let err = post_until_accepted(now + Duration::from_secs(60), now, || {
            *calls.borrow_mut() += 1;
            async { answer(200) }
        })
        .await
        .expect_err("exhausted send_deadline must fail without posting");
        assert!(err.contains("deadline"), "{err}");
        assert_eq!(*calls.borrow(), 0, "must NOT issue post() after deadline");

        // 2. Stalled post() is capped strictly at send_deadline (e.g., 5s remaining).
        let t0 = Instant::now();
        let err2 = post_until_accepted(
            t0 + Duration::from_secs(60),
            t0 + Duration::from_secs(5),
            std::future::pending::<Reply>,
        )
        .await
        .expect_err("stalled post must abort at send_deadline");
        assert!(err2.contains("deadline"), "{err2}");
        assert_eq!(t0.elapsed(), Duration::from_secs(5));
    }

    /// The Lambda must outlive the window plus the posts around it, and the
    /// invocation-wide send deadline must leave >= 10s headroom before SIGKILL.
    #[test]
    fn test_resend_deadline_window_fits_the_lambda_timeout() {
        let tf = include_str!("../../../../deploy/aws/terraform/telegram-webhook-lambda.tf");
        let timeout: u64 = tf
            .lines()
            .find_map(|line| line.trim().strip_prefix("timeout "))
            .and_then(|rest| rest.split_whitespace().nth(1))
            .and_then(|secs| secs.parse().ok())
            .expect("the function sets a timeout");
        assert!(timeout >= RESEND_WINDOW_SECS + 3 * super::super::TELEGRAM_TIMEOUT_SECONDS);
        assert!(
            INVOCATION_SEND_DEADLINE_SECS + 10 <= timeout,
            "INVOCATION_SEND_DEADLINE_SECS ({INVOCATION_SEND_DEADLINE_SECS}s) must leave >= 10s inside Lambda timeout ({timeout}s)"
        );
        const {
            assert!(RESEND_WINDOW_SECS < INVOCATION_SEND_DEADLINE_SECS);
        }
    }
}
