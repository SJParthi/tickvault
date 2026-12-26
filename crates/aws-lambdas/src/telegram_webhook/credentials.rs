//! The Telegram bot token and chat id the relay sends with.
//!
//! Read from SSM and kept for [`CREDENTIAL_TTL_SECS`] in a warm container. A
//! new value written to SSM is therefore picked up within five minutes, or at
//! once when Telegram refuses the old one (`credentials_refused`). Until
//! 2026-12-24 the first values read were kept for the container's whole life,
//! so after a rotation every page failed until AWS recycled it.
//!
//! A failed re-read never throws away values that may still work: the relay
//! keeps sending with the last ones it read. Values are never logged, and
//! [`Credentials`] has no `Debug` for that reason.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use lambda_runtime::Error;
use serde_json::Value;
use tracing::warn;

/// How long a warm container sends with what it last read, as the deploy
/// watchdog does with its own token.
const CREDENTIAL_TTL_SECS: u64 = 300;

/// The longest a re-read may take while older values are at hand. The Lambda
/// has 15 s and one POST may use 8 of them, so an SSM that hangs must not use
/// up the time the page itself needs.
const REREAD_LIMIT_SECS: u64 = 3;

/// One bot token and the chat it posts to.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct Credentials {
    pub(super) token: String,
    pub(super) chat_id: String,
}

/// The last values read and when.
type Saved = Mutex<Option<(Credentials, Instant)>>;

static SAVED: Saved = Mutex::new(None);

/// The credentials to send with: the saved ones while they are fresh, else a
/// new read, else (the read failed) the saved ones whatever their age. An
/// error only when nothing was ever read.
pub(super) async fn current_credentials() -> Result<Credentials, Error> {
    current_from(&SAVED, Instant::now(), read_from_ssm).await
}

/// Reads both values again, whatever the saved ones' age. `None` when the
/// read failed (logged here).
pub(super) async fn reread_credentials() -> Option<Credentials> {
    reread_from(&SAVED, Instant::now(), read_from_ssm).await
}

async fn current_from<F, Fut>(saved: &Saved, now: Instant, read: F) -> Result<Credentials, Error>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<Credentials, Error>>,
{
    let last = lock(saved).clone();
    if let Some((credentials, at)) = &last
        && now.saturating_duration_since(*at) < Duration::from_secs(CREDENTIAL_TTL_SECS)
    {
        return Ok(credentials.clone());
    }
    let outcome = if last.is_some() {
        bounded(read()).await
    } else {
        read().await
    };
    match (outcome, last) {
        (Ok(fresh), _) => {
            *lock(saved) = Some((fresh.clone(), now));
            Ok(fresh)
        }
        (Err(_), Some((credentials, _))) => {
            warn!("could not re-read the Telegram credentials; sending with the last ones read");
            Ok(credentials)
        }
        (Err(err), None) => Err(err),
    }
}

async fn reread_from<F, Fut>(saved: &Saved, now: Instant, read: F) -> Option<Credentials>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<Credentials, Error>>,
{
    match bounded(read()).await {
        Ok(fresh) => {
            *lock(saved) = Some((fresh.clone(), now));
            Some(fresh)
        }
        Err(_) => {
            warn!("Telegram refused the saved credentials and reading them again failed");
            None
        }
    }
}

/// `read`, given up after [`REREAD_LIMIT_SECS`].
async fn bounded(
    read: impl Future<Output = Result<Credentials, Error>>,
) -> Result<Credentials, Error> {
    match tokio::time::timeout(Duration::from_secs(REREAD_LIMIT_SECS), read).await {
        Ok(outcome) => outcome,
        Err(_) => Err(Error::from(
            "reading the Telegram credentials took too long",
        )),
    }
}

fn lock(saved: &Saved) -> std::sync::MutexGuard<'_, Option<(Credentials, Instant)>> {
    saved
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Upper bound (seconds) on a cold-start SSM credential pair fetch.
const COLD_READ_LIMIT_SECS: u64 = 10;

/// Both values from SSM, fetched concurrently via `tokio::try_join!` and
/// bounded by [`COLD_READ_LIMIT_SECS`] (10s). Secret VALUES are never logged.
async fn read_from_ssm() -> Result<Credentials, Error> {
    let token_param = std::env::var("TELEGRAM_BOT_TOKEN_SSM_PARAM")
        .unwrap_or_else(|_| "/tickvault/prod/telegram/bot-token".to_string());
    let chat_param = std::env::var("TELEGRAM_CHAT_ID_SSM_PARAM")
        .unwrap_or_else(|_| "/tickvault/prod/telegram/chat-id".to_string());
    read_pair_bounded(&token_param, &chat_param, super::fetch_ssm_secret).await
}

async fn read_pair_bounded<'a, F, Fut>(
    token_param: &'a str,
    chat_param: &'a str,
    fetch: F,
) -> Result<Credentials, Error>
where
    F: Fn(&'a str) -> Fut,
    Fut: Future<Output = Result<String, Error>>,
{
    let pair = async {
        let (token, chat_id) = tokio::try_join!(fetch(token_param), fetch(chat_param))?;
        Ok::<Credentials, Error>(Credentials { token, chat_id })
    };
    match tokio::time::timeout(Duration::from_secs(COLD_READ_LIMIT_SECS), pair).await {
        Ok(outcome) => outcome,
        Err(_) => Err(Error::from(
            "reading the Telegram credentials from SSM timed out",
        )),
    }
}

/// True when at least one failure of this send result is Telegram refusing
/// the token (401, or 404 for a token it does not know) or the chat (403, or
/// a 400 naming the chat). Rate limits, bad text and network errors are not.
pub(super) fn credentials_refused(result: &Value) -> bool {
    result["failures"].as_array().is_some_and(|failures| {
        failures.iter().filter_map(Value::as_str).any(|f| {
            ["http 401:", "http 403:", "http 404:"]
                .iter()
                .any(|prefix| f.starts_with(prefix))
                || (f.starts_with("http 400:") && f.contains("chat not found"))
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn creds(token: &str, chat_id: &str) -> Credentials {
        Credentials {
            token: token.to_string(),
            chat_id: chat_id.to_string(),
        }
    }

    async fn refused_read() -> Result<Credentials, Error> {
        Err(Error::from("fixture: SSM unavailable"))
    }

    /// `current_credentials`' rule, on a private cache.
    #[tokio::test]
    async fn test_current_credentials_are_read_again_after_the_time_limit() {
        let saved: Saved = Mutex::new(None);
        let t0 = Instant::now();
        // Nothing saved and nothing readable: an error, so SNS retries.
        assert!(current_from(&saved, t0, refused_read).await.is_err());

        let old = current_from(&saved, t0, || async { Ok(creds("old", "1")) }).await;
        assert!(old.is_ok_and(|c| c == creds("old", "1")));

        // Inside the limit the saved values are used without a read.
        let inside = t0 + Duration::from_secs(CREDENTIAL_TTL_SECS - 1);
        let kept = current_from(&saved, inside, refused_read).await;
        assert!(kept.is_ok_and(|c| c == creds("old", "1")));

        // Past it a failed read keeps the last values rather than losing a page.
        let past = t0 + Duration::from_secs(CREDENTIAL_TTL_SECS);
        let kept = current_from(&saved, past, refused_read).await;
        assert!(kept.is_ok_and(|c| c == creds("old", "1")));

        // And a good read replaces them.
        let fresh = current_from(&saved, past, || async { Ok(creds("old", "2")) }).await;
        assert!(fresh.is_ok_and(|c| c == creds("old", "2")));
        let kept = current_from(&saved, past, refused_read).await;
        assert!(kept.is_ok_and(|c| c == creds("old", "2")));
    }

    /// `reread_credentials` ignores the age and saves what it read.
    #[tokio::test]
    async fn test_reread_credentials_replaces_fresh_values() {
        let saved: Saved = Mutex::new(Some((creds("old", "1"), Instant::now())));
        let now = Instant::now();
        assert!(reread_from(&saved, now, refused_read).await.is_none());
        let fresh = reread_from(&saved, now, || async { Ok(creds("new", "1")) }).await;
        assert!(fresh.is_some_and(|c| c == creds("new", "1")));
        let next = current_from(&saved, now, refused_read).await;
        assert!(next.is_ok_and(|c| c == creds("new", "1")));
    }

    /// An SSM that never answers costs a few seconds, never the page: the last
    /// values are used, and a re-read gives up.
    #[tokio::test(start_paused = true)]
    async fn test_a_hung_reread_falls_back_to_the_last_values() {
        let t0 = Instant::now();
        let saved: Saved = Mutex::new(Some((creds("old", "1"), t0)));
        let hung = std::future::pending::<Result<Credentials, Error>>;
        let past = t0 + Duration::from_secs(CREDENTIAL_TTL_SECS);
        let kept = current_from(&saved, past, hung).await;
        assert!(kept.is_ok_and(|c| c == creds("old", "1")));
        assert!(reread_from(&saved, past, hung).await.is_none());
    }

    #[test]
    fn test_credentials_refused_only_for_a_refused_token_or_chat() {
        for (failure, refused) in [
            ("http 401: {\"description\":\"Unauthorized\"}", true),
            ("http 403: Forbidden: bot was blocked by the user", true),
            ("http 404: Not Found", true),
            ("http 400: Bad Request: chat not found", true),
            ("http 400: Bad Request: message is too long", false),
            ("http 429: Too Many Requests", false),
            ("http 500: 401", false),
            ("error sending request", false),
        ] {
            let result = json!({"sent": 0, "failures": [failure], "records": 1});
            assert_eq!(credentials_refused(&result), refused, "{failure}");
        }
        assert!(!credentials_refused(&json!({"sent": 1, "failures": []})));
    }

    #[tokio::test(start_paused = true)]
    async fn test_wave44_read_pair_bounded_runs_concurrently_and_caps_at_10s() {
        // 1. Two 6s SSM reads run concurrently via tokio::try_join! -> 6s total, not 12s.
        let t0 = tokio::time::Instant::now();
        let got = read_pair_bounded("/bot", "/chat", |param| async move {
            tokio::time::sleep(Duration::from_secs(6)).await;
            Ok(format!("val:{param}"))
        })
        .await
        .expect("concurrent reads inside 10s must succeed");
        assert_eq!(t0.elapsed(), Duration::from_secs(6));
        assert!(got == creds("val:/bot", "val:/chat"));

        // 2. A hung SSM parameter read aborts cleanly at COLD_READ_LIMIT_SECS (10s).
        let t1 = tokio::time::Instant::now();
        let err = read_pair_bounded("/bot", "/chat", |_param| {
            std::future::pending::<Result<String, Error>>()
        })
        .await
        .err()
        .expect("hung SSM read must time out");
        assert_eq!(t1.elapsed(), Duration::from_secs(COLD_READ_LIMIT_SECS));
        assert!(err.to_string().contains("timed out"), "{err}");
    }
}
