//! Asks for the closing auction again after an 805 (2026-12-24).
//!
//! While the main feed recovers from an 805 (too many connections), Socket 0
//! refuses the subscribe, and a reconnect replay drops a set it held. The feed
//! usually recovers within minutes, but nothing asked again, so the whole
//! auction was missed. Dhan does not send it twice. Cold: one step per
//! scheduler look (at most 15 s apart) of one window a day. O(1).
//! That the scheduler uses it is pinned by `tests/cas_receipt_wiring_guard.rs`.

use std::future::Future;

use tickvault_core::websocket::pool_supervisor::LiveSubscriptionCommand;
use tickvault_core::websocket::pool_supervisor::cas::CasOutcome;
use tokio::sync::{mpsc, oneshot};

use super::{CAS_CMD_SEND_TIMEOUT, CasWaitOutcome, await_cas_op_or_shutdown};

/// Whether the auction set still has to be asked for again.
#[derive(Debug, Default)]
pub(super) struct HaltedRetry {
    owed: bool,
    /// What the day had applied when the last retry went out (0 before one).
    /// A refused retry falls back to it, so the daily receipt never says
    /// nothing was subscribed on a day that lost only part of the auction.
    pub(super) applied_before: usize,
}

impl HaltedRetry {
    /// Reads one subscribe answer: an 805 refusal is owed a retry.
    pub(super) fn note(&mut self, outcome: &CasOutcome) {
        self.owed |= matches!(
            outcome,
            CasOutcome::Refused {
                reason: CasOutcome::REASON_HALTED_805
            }
        );
    }

    /// Whether to send now: a retry is owed (`replay_dropped` adds one), no
    /// earlier subscribe is still unanswered, and the main feed has recovered.
    pub(super) fn due(
        &mut self,
        replay_dropped: bool,
        answer_pending: bool,
        main_feed_recovered: bool,
    ) -> bool {
        self.owed |= replay_dropped;
        self.owed && !answer_pending && main_feed_recovered
    }

    /// Sends the subscribe and returns its answer channel. A command Socket 0
    /// would not take leaves the retry owed, for the next look.
    pub(super) async fn send<S>(
        &mut self,
        tx: &mpsc::Sender<LiveSubscriptionCommand>,
        command: impl FnOnce(oneshot::Sender<CasOutcome>) -> LiveSubscriptionCommand,
        shutdown: S,
    ) -> Option<oneshot::Receiver<CasOutcome>>
    where
        S: Future<Output = ()>,
    {
        let (ack_tx, ack_rx) = oneshot::channel();
        match await_cas_op_or_shutdown(CAS_CMD_SEND_TIMEOUT, tx.send(command(ack_tx)), shutdown)
            .await
        {
            CasWaitOutcome::Completed(Ok(())) => {
                self.owed = false;
                Some(ack_rx)
            }
            CasWaitOutcome::Completed(Err(_))
            | CasWaitOutcome::TimedOut
            | CasWaitOutcome::Shutdown => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HALTED: CasOutcome = CasOutcome::Refused {
        reason: CasOutcome::REASON_HALTED_805,
    };

    #[test]
    fn test_due_only_after_an_805_refusal_once_the_feed_recovered() {
        let mut retry = HaltedRetry::default();
        for other in [
            CasOutcome::Applied { subscribed: 5 },
            CasOutcome::Refused {
                reason: CasOutcome::REASON_ABORTED_804,
            },
            CasOutcome::Refused {
                reason: CasOutcome::REASON_RESPAWN_USED,
            },
        ] {
            retry.note(&other);
            assert!(!retry.due(false, false, true), "{other:?}");
        }
        retry.note(&HALTED);
        assert!(!retry.due(false, false, false), "still recovering");
        assert!(!retry.due(false, true, true), "an answer is pending");
        assert!(retry.due(false, false, true));
    }

    #[test]
    fn test_due_after_a_dropped_replay() {
        let mut retry = HaltedRetry::default();
        assert!(!retry.due(true, false, false));
        assert!(retry.due(false, false, true), "the drop is remembered");
    }

    #[tokio::test]
    async fn test_send_settles_the_retry_only_when_the_socket_took_it() {
        let command = |ack| LiveSubscriptionCommand::CasUnsubscribe {
            session_day_ist: 2026_1224,
            ack: Some(ack),
        };
        let mut retry = HaltedRetry::default();
        retry.note(&HALTED);
        let (tx, mut rx) = mpsc::channel(1);
        let never = std::future::pending::<()>;
        assert!(retry.send(&tx, command, never()).await.is_some());
        assert!(rx.try_recv().is_ok(), "the command reached the socket");
        assert!(!retry.due(false, false, true), "sent once per refusal");

        retry.note(&HALTED);
        drop(rx);
        assert!(retry.send(&tx, command, never()).await.is_none());
        assert!(retry.due(false, false, true), "still owed");
    }
}
