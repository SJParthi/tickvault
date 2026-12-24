//! What a live top-up (`LiveSubscriptionCommand::Extend`) tells the caller
//! when its wire budget runs out, and its `ws_event_audit` row (2026-12-24).
//!
//! Until then a top-up wrote no row, so the table's last word on a socket
//! that gained 1,000 contracts at 09:16 was the count it connected with.

use super::{ExtendOutcome, ResubscribeAudit, SubscribeGuard, SubscribeInstrument};

/// The answer to a top-up that stopped on its wire budget. When the only
/// thing outstanding was the write that timed out, the guard still names
/// every offered instrument, which is what `Held` means. O(1).
pub(super) fn budget_outcome(not_held: Vec<SubscribeInstrument>) -> ExtendOutcome {
    if not_held.is_empty() {
        ExtendOutcome::Held
    } else {
        ExtendOutcome::Truncated { not_held }
    }
}

/// The answer to a top-up a closing socket cut short. A redial (or the 805
/// probe) replays the whole guard: `Held`. A socket parked for good replays
/// nothing, so everything added from `start` on leaves the guard and the
/// caller may give it to another socket (2026-12-24; it was told `Held`, and
/// those contracts were ticked as subscribed on a dead line). Cold.
pub(super) fn interrupted_outcome(
    guard: &mut SubscribeGuard,
    start: usize,
    parked: bool,
) -> ExtendOutcome {
    if parked {
        drop(guard.take_from(start));
        ExtendOutcome::Refused
    } else {
        ExtendOutcome::Held
    }
}

/// The row's reason. `topup_unconfirmed` is a top-up whose guard names all
/// of it although not every write was acknowledged: a socket that closed
/// part-way (the replay sends the set) or a last write that timed out. O(1).
const fn topup_reason(outcome: &ExtendOutcome, sent: usize, offered: usize) -> &'static str {
    match outcome {
        ExtendOutcome::Held if sent < offered => "topup_unconfirmed",
        ExtendOutcome::Held => "topup_applied",
        ExtendOutcome::Truncated { .. } => "topup_truncated",
        ExtendOutcome::Refused => "topup_refused",
    }
}

/// Writes one `subscription_resubscribed` row for one top-up: `added` is what
/// the writer acknowledged, `held` the socket's count afterwards. `offered`
/// counts only what the socket did not already hold, so a re-offer of held
/// contracts is not read as unconfirmed. Once per command, never per frame:
/// one `try_send`. O(1).
pub(super) fn emit_topup(
    audit: ResubscribeAudit,
    outcome: &ExtendOutcome,
    sent: usize,
    offered: usize,
    held: usize,
) {
    audit.emit(topup_reason(outcome, sent, offered), sent, 0, held);
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use super::{budget_outcome, topup_reason};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    fn ids(range: std::ops::Range<u64>) -> Vec<SubscribeInstrument> {
        range
            .map(|security_id| SubscribeInstrument {
                security_id,
                segment: ExchangeSegment::NseFno,
            })
            .collect()
    }

    #[test]
    fn budget_outcome_is_held_only_when_nothing_was_cut() {
        assert_eq!(budget_outcome(Vec::new()), ExtendOutcome::Held);
        assert_eq!(
            budget_outcome(ids(1..3)),
            ExtendOutcome::Truncated {
                not_held: ids(1..3)
            }
        );
    }

    #[test]
    fn topup_reason_names_every_outcome() {
        assert_eq!(topup_reason(&ExtendOutcome::Held, 5, 5), "topup_applied");
        assert_eq!(
            topup_reason(&ExtendOutcome::Held, 3, 5),
            "topup_unconfirmed"
        );
        assert_eq!(
            topup_reason(
                &ExtendOutcome::Truncated {
                    not_held: Vec::new()
                },
                3,
                5
            ),
            "topup_truncated"
        );
        assert_eq!(topup_reason(&ExtendOutcome::Refused, 0, 5), "topup_refused");
    }

    /// `emit_topup` is called once per top-up, after every outcome is decided.
    #[test]
    fn emit_topup_runs_once_per_topup_before_the_answer() {
        let src = include_str!("../pool_supervisor.rs");
        let prod = src.split("#[cfg(test)]").next().unwrap_or(src);
        let arm = prod
            .find("Ok(LiveSubscriptionCommand::Extend { more, ack }) => {")
            .expect("the top-up arm");
        let end = prod[arm..].find("ack.send(outcome)").expect("the answer");
        let body = &prod[arm..arm + end];
        assert_eq!(body.matches("topup_audit::emit_topup(").count(), 1);
        assert!(body.contains("ResubscribeAudit::new(supervisor.slot(), &[], &more);"));
        assert!(
            body.contains("offered = guard.len().saturating_sub(start);"),
            "a contract the guard already held is not an unconfirmed one"
        );
    }

    /// The writer's behaviour on a slow link: one subscribe is answered only
    /// after the caller stopped waiting, as the real writer task does.
    struct LateWriter {
        batches: Arc<Mutex<Vec<Vec<u64>>>>,
        /// Which subscribe call (0-based) is answered late.
        late_call: usize,
        /// When the first connection closes; later ones stay open.
        closes_at: Option<tokio::time::Instant>,
    }

    impl DhanFeedSocket for LateWriter {
        fn connect(
            &mut self,
        ) -> impl std::future::Future<Output = Result<(), SocketFailure>> + Send {
            std::future::ready(Ok(()))
        }
        fn write_generation(&self) -> u64 {
            1
        }
        fn send_subscribe(&mut self, batch: &[SubscribeInstrument]) -> WriteTicket {
            let mut batches = self.batches.lock().expect("batches");
            let call = batches.len();
            batches.push(batch.iter().map(|i| i.security_id).collect());
            if call != self.late_call {
                return WriteTicket::resolved(1, Ok(()));
            }
            let (ticket, reply) = WriteTicket::pending(1);
            tokio::spawn(async move {
                tokio::time::sleep(SWAP_WIRE_BUDGET * 2).await;
                reply.send(Ok(()));
            });
            ticket
        }
        fn send_ping(&mut self) -> WriteTicket {
            WriteTicket::resolved(1, Ok(()))
        }
        fn recv(&mut self) -> impl std::future::Future<Output = SocketEvent> + Send {
            let closes_at = self.closes_at;
            async move {
                match closes_at {
                    Some(at) => {
                        tokio::time::sleep_until(at).await;
                        SocketEvent::Closed { code: None }
                    }
                    None => std::future::pending().await,
                }
            }
        }
        fn close<F>(
            &mut self,
            _on_frame: F,
        ) -> impl std::future::Future<Output = Option<DisconnectCode>> + Send
        where
            F: FnMut(Bytes) + Send,
        {
            self.closes_at = None;
            std::future::ready(None)
        }
        fn take_owed_close(&mut self) -> Option<DisconnectCode> {
            None
        }
    }

    #[derive(Default)]
    struct StopSink(AtomicBool);

    impl FrameSink for StopSink {
        fn accept(&self, _frame: Bytes) -> FrameSinkOutcome {
            FrameSinkOutcome::Captured
        }
        fn stop_requested(&self) -> bool {
            self.0.load(Ordering::Acquire)
        }
    }

    /// Tops up a socket holding 10 instruments with `more`, answering call
    /// `late_call` late, then closes and lets it reconnect. Returns the answer
    /// and every subscribe batch, the replay's included.
    async fn run_topup(
        more: Vec<SubscribeInstrument>,
        late_call: usize,
    ) -> (ExtendOutcome, Vec<Vec<u64>>) {
        let batches = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::new(StopSink::default());
        let endpoint = DhanEndpointType::MainFeed;
        let slot = ConnectionSlot {
            account: crate::websocket::pool_budget::DhanAccount::Primary,
            endpoint,
            pool_index: 1,
            global_index: 1,
        };
        let guard = SubscribeGuard::try_new(endpoint, ids(0..10)).expect("inside cap");
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
        tx.send(LiveSubscriptionCommand::Extend {
            more,
            ack: Some(ack_tx),
        })
        .await
        .expect("channel open");
        let task = tokio::spawn(run_connection_with_commands(
            LateWriter {
                batches: Arc::clone(&batches),
                late_call,
                closes_at: Some(tokio::time::Instant::now() + Duration::from_secs(8)),
            },
            ConnectionSupervisor::new(slot, Instant::now()),
            guard,
            Arc::clone(&sink),
            |_request: TokenRefreshRequest| {
                std::future::ready(TokenRefreshReport {
                    presented: 0,
                    outcome: TokenRefreshOutcome::Failed,
                })
            },
            Some(rx),
        ));
        let outcome = ack_rx.await.expect("the top-up is answered");
        tokio::time::sleep(Duration::from_secs(60)).await;
        sink.0.store(true, Ordering::Release);
        let exit = tokio::time::timeout(Duration::from_secs(120), task)
            .await
            .expect("a stopped socket parks")
            .expect("task");
        assert_eq!(exit, ConnectionExit::Parked(ParkReason::Shutdown));
        drop(tx);
        let batches = std::mem::take(&mut *batches.lock().expect("batches"));
        (outcome, batches)
    }

    /// Until 2026-12-24 the timed-out batch was cut from the guard and handed
    /// back as not subscribed although the writer still sent it, so Dhan
    /// streamed 100 contracts the guard did not name.
    #[tokio::test(start_paused = true)]
    async fn test_regression_a_late_topup_batch_stays_in_the_guard() {
        // Calls: 0 = the dial's 10, 1 and 2 = the top-up's first 200.
        let (outcome, batches) = run_topup(ids(10..310), 2).await;
        assert_eq!(
            outcome,
            ExtendOutcome::Truncated {
                not_held: ids(210..310)
            },
            "only the batch that never reached the writer goes back"
        );
        let replay: Vec<u64> = batches[3..].concat();
        assert_eq!(
            replay,
            (0..210).collect::<Vec<u64>>(),
            "the reconnect replays the late batch too"
        );
    }

    /// A last batch that is only late leaves nothing to offer again.
    #[tokio::test(start_paused = true)]
    async fn test_regression_a_topup_whose_last_batch_is_late_is_held() {
        let (outcome, batches) = run_topup(ids(10..110), 1).await;
        assert_eq!(outcome, ExtendOutcome::Held);
        assert_eq!(
            batches[2..].concat(),
            (0..110).collect::<Vec<u64>>(),
            "and the replay still carries it"
        );
    }
}
