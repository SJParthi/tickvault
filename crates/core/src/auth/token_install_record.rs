//! One record per new Dhan token: who asked, how it was got, when it ends.
//!
//! Only the timed renewal used to say so. A token replaced mid-day (a refused
//! socket, a wake-up, the profile watchdog) left no line, so "how many tokens
//! did we make today, and why?" could not be answered. Both places that store
//! a new token now log one line and count it here. The token itself never
//! reaches either.

use std::sync::atomic::{AtomicU8, Ordering};

use tracing::info;

/// Counter of tokens this process obtained, by who asked and how. Local
/// `/metrics` only.
const TOKENS_OBTAINED_METRIC: &str = "tv_dhan_tokens_obtained_total";

/// Who asked for the new token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum TokenTrigger {
    /// The login at start.
    Boot = 0,
    /// The timed daily renewal.
    Scheduled = 1,
    /// A wake-up or sweep that found too little time left.
    LowHeadroom = 2,
    /// A caller that asked outright (the profile watchdog among them).
    Explicit = 3,
    /// A price socket told that its login is no longer valid.
    StaleCredential = 4,
}

impl TokenTrigger {
    const ALL: [Self; 5] = [
        Self::Boot,
        Self::Scheduled,
        Self::LowHeadroom,
        Self::Explicit,
        Self::StaleCredential,
    ];

    const fn as_str(self) -> &'static str {
        match self {
            Self::Boot => "boot",
            Self::Scheduled => "scheduled",
            Self::LowHeadroom => "low_headroom",
            Self::Explicit => "explicit",
            Self::StaleCredential => "stale_credential",
        }
    }
}

/// How the token was got.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TokenMethod {
    /// `RenewToken` on the current token.
    Renewed,
    /// A fresh login (`generateAccessToken`).
    LoggedIn,
}

impl TokenMethod {
    const ALL: [Self; 2] = [Self::Renewed, Self::LoggedIn];

    const fn as_str(self) -> &'static str {
        match self {
            Self::Renewed => "renewed",
            Self::LoggedIn => "logged_in",
        }
    }
}

/// Who the token now being obtained is for. Written only by the caller that
/// holds the renewal gate; before any renewal it reads [`TokenTrigger::Boot`].
#[derive(Debug, Default)]
pub(super) struct CurrentTrigger(AtomicU8);

impl CurrentTrigger {
    pub(super) fn set(&self, trigger: TokenTrigger) {
        self.0.store(trigger as u8, Ordering::Release);
    }

    fn get(&self) -> TokenTrigger {
        let stored = self.0.load(Ordering::Acquire);
        TokenTrigger::ALL
            .into_iter()
            .find(|trigger| *trigger as u8 == stored)
            .unwrap_or(TokenTrigger::Explicit)
    }

    /// Logs and counts one token stored for this trigger.
    pub(super) fn note_token_obtained(&self, method: TokenMethod, expires_at: &str) {
        let trigger = self.get().as_str();
        let method = method.as_str();
        info!(trigger, method, expires_at, "a new Dhan token was obtained");
        metrics::counter!(TOKENS_OBTAINED_METRIC, "trigger" => trigger, "method" => method)
            .increment(1);
    }
}

/// Registers every series at 0, so "none today" is a real answer.
pub(super) fn register_tokens_obtained() {
    for trigger in TokenTrigger::ALL {
        for method in TokenMethod::ALL {
            metrics::counter!(
                TOKENS_OBTAINED_METRIC,
                "trigger" => trigger.as_str(),
                "method" => method.as_str()
            )
            .increment(0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::metric_totals::MetricTotals;

    #[test]
    fn test_note_token_obtained_counts_the_current_trigger_and_starts_at_boot() {
        let totals = MetricTotals::default();
        let current = CurrentTrigger::default();
        metrics::with_local_recorder(&totals, || {
            register_tokens_obtained();
            current.note_token_obtained(TokenMethod::LoggedIn, "t");
            current.set(TokenTrigger::StaleCredential);
            current.note_token_obtained(TokenMethod::Renewed, "t");
        });
        let count = |trigger: TokenTrigger, method: TokenMethod| {
            totals.counter(&format!(
                "{TOKENS_OBTAINED_METRIC}{{method={},trigger={}}}",
                method.as_str(),
                trigger.as_str()
            ))
        };
        for trigger in TokenTrigger::ALL {
            for method in TokenMethod::ALL {
                let expected = u64::from(matches!(
                    (trigger, method),
                    (TokenTrigger::Boot, TokenMethod::LoggedIn)
                        | (TokenTrigger::StaleCredential, TokenMethod::Renewed)
                ));
                assert_eq!(
                    count(trigger, method),
                    Some(expected),
                    "{trigger:?} {method:?}"
                );
            }
        }
    }

    #[test]
    fn test_current_trigger_set_reads_back_every_trigger() {
        let current = CurrentTrigger::default();
        for trigger in TokenTrigger::ALL {
            current.set(trigger);
            assert_eq!(current.get(), trigger);
        }
    }
}
