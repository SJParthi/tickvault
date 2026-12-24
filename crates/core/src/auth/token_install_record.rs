//! One record per Dhan token event: who asked, how it was got, when it ends.
//!
//! Only the timed renewal used to say so. A token replaced mid-day (a refused
//! socket, a wake-up, the profile watchdog) left no line, so "how many tokens
//! did we make today, and why?" could not be answered. Both places that store
//! a new token now log one line and count it here. The token itself never
//! reaches either.
//!
//! Since 2026-12-24 each new token, each shared or saved token taken over at
//! start, and each try that failed or was put off is also one row of
//! `token_event_audit` (`tickvault_storage::token_event_audit_persistence`).

use std::sync::atomic::{AtomicU8, Ordering};

use tickvault_common::constants::IST_UTC_OFFSET_NANOS;
use tickvault_storage::token_event_audit_persistence::{
    TokenEventRow, TokenEventSender, token_event_sender,
};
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

/// What became of a token at start, or of a try to get one, when no new token
/// was made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TokenNote {
    /// The shared token was taken over and Dhan accepted it.
    SharedAdopted,
    /// The shared token was taken over; Dhan could not be asked.
    SharedAdoptedUnverified,
    /// The saved file's token was taken over and Dhan accepted it.
    SavedAdopted,
    /// The try was put off (login cooldown, lost lock): Dhan was not asked to
    /// log in.
    Deferred,
    /// The try failed.
    Failed,
}

impl TokenNote {
    /// `(method, outcome)` as stored.
    const fn words(self) -> (&'static str, &'static str) {
        match self {
            Self::SharedAdopted => ("shared_parameter", "adopted"),
            Self::SharedAdoptedUnverified => ("shared_parameter", "adopted_unverified"),
            Self::SavedAdopted => ("saved_file", "adopted"),
            Self::Deferred => ("renew_or_login", "deferred"),
            Self::Failed => ("renew_or_login", "failed"),
        }
    }
}

/// The token held after an event, without the token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct HeldToken {
    /// When it ends (UTC epoch nanos), `None` when none is held.
    pub(super) expires_at_utc_nanos: Option<i64>,
    /// Tokens this process has installed so far.
    pub(super) generation: u64,
}

/// Who the token now being obtained is for, and where its events are stored.
/// The trigger is written only by the caller that holds the renewal gate;
/// before any renewal it reads [`TokenTrigger::Boot`].
#[derive(Debug)]
pub(super) struct CurrentTrigger {
    trigger: AtomicU8,
    /// `None` in a process that never started the event log (every unit test).
    rows: Option<TokenEventSender>,
}

impl Default for CurrentTrigger {
    fn default() -> Self {
        Self::with_rows(token_event_sender())
    }
}

impl CurrentTrigger {
    pub(super) fn with_rows(rows: Option<TokenEventSender>) -> Self {
        Self {
            trigger: AtomicU8::new(TokenTrigger::Boot as u8),
            rows,
        }
    }

    pub(super) fn set(&self, trigger: TokenTrigger) {
        self.trigger.store(trigger as u8, Ordering::Release);
    }

    fn get(&self) -> TokenTrigger {
        let stored = self.trigger.load(Ordering::Acquire);
        TokenTrigger::ALL
            .into_iter()
            .find(|trigger| *trigger as u8 == stored)
            .unwrap_or(TokenTrigger::Explicit)
    }

    /// Logs, counts and stores one token obtained for this trigger.
    pub(super) fn note_token_obtained(
        &self,
        method: TokenMethod,
        expires_at: &str,
        held: HeldToken,
    ) {
        let trigger = self.get().as_str();
        let method = method.as_str();
        info!(trigger, method, expires_at, "a new Dhan token was obtained");
        metrics::counter!(TOKENS_OBTAINED_METRIC, "trigger" => trigger, "method" => method)
            .increment(1);
        self.store(method, method, held);
    }

    /// Stores an event that made no new token. The caller logs it.
    pub(super) fn note_token_event(&self, note: TokenNote, held: HeldToken) {
        let (method, outcome) = note.words();
        self.store(method, outcome, held);
    }

    /// Queues one row; never waits. A refused row is logged and counted by
    /// the queue.
    fn store(&self, method: &'static str, outcome: &'static str, held: HeldToken) {
        let Some(rows) = &self.rows else {
            return;
        };
        let now_utc = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0);
        let _queued = rows.record(TokenEventRow {
            ts_ist_nanos: now_utc.saturating_add(IST_UTC_OFFSET_NANOS),
            trigger: self.get().as_str(),
            method,
            outcome,
            expires_at_ist_nanos: held
                .expires_at_utc_nanos
                .map(|end| end.saturating_add(IST_UTC_OFFSET_NANOS)),
            generation: i64::try_from(held.generation).unwrap_or(i64::MAX),
        });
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

    const HELD: HeldToken = HeldToken {
        expires_at_utc_nanos: Some(1_000),
        generation: 3,
    };

    /// Every outcome is one row, with who asked, where from, and the end of
    /// the token held in IST.
    #[test]
    fn test_note_token_event_and_note_token_obtained_store_one_row_per_outcome() {
        let (sender, mut rows) = TokenEventSender::channel(16);
        let current = CurrentTrigger::with_rows(Some(sender));
        current.note_token_event(TokenNote::SharedAdopted, HELD);
        current.note_token_event(TokenNote::SharedAdoptedUnverified, HELD);
        current.note_token_event(TokenNote::SavedAdopted, HELD);
        current.set(TokenTrigger::Scheduled);
        current.note_token_obtained(TokenMethod::Renewed, "t", HELD);
        current.note_token_obtained(TokenMethod::LoggedIn, "t", HELD);
        current.set(TokenTrigger::StaleCredential);
        current.note_token_event(TokenNote::Deferred, HELD);
        current.note_token_event(
            TokenNote::Failed,
            HeldToken {
                expires_at_utc_nanos: None,
                generation: u64::MAX,
            },
        );
        for (trigger, method, outcome) in [
            ("boot", "shared_parameter", "adopted"),
            ("boot", "shared_parameter", "adopted_unverified"),
            ("boot", "saved_file", "adopted"),
            ("scheduled", "renewed", "renewed"),
            ("scheduled", "logged_in", "logged_in"),
            ("stale_credential", "renew_or_login", "deferred"),
        ] {
            let row = rows.try_recv().expect("a row per event");
            assert_eq!(
                (row.trigger, row.method, row.outcome),
                (trigger, method, outcome)
            );
            assert_eq!(row.expires_at_ist_nanos, Some(1_000 + IST_UTC_OFFSET_NANOS));
            assert_eq!(row.generation, 3);
            assert!(row.ts_ist_nanos > IST_UTC_OFFSET_NANOS);
        }
        let last = rows.try_recv().expect("the failed row");
        assert_eq!(last.outcome, "failed");
        assert_eq!(last.expires_at_ist_nanos, None, "no token is held");
        assert_eq!(last.generation, i64::MAX);
        assert!(rows.try_recv().is_err(), "nothing else was stored");
    }

    #[test]
    fn test_note_token_obtained_counts_the_current_trigger_and_starts_at_boot() {
        let totals = MetricTotals::default();
        let current = CurrentTrigger::default();
        metrics::with_local_recorder(&totals, || {
            register_tokens_obtained();
            current.note_token_obtained(TokenMethod::LoggedIn, "t", HELD);
            current.set(TokenTrigger::StaleCredential);
            current.note_token_obtained(TokenMethod::Renewed, "t", HELD);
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
