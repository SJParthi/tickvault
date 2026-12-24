//! One outage, one `disconnected` audit row (2026-12-24).
//!
//! The connection loop reports a close on every path back to a dial, and a
//! failed redial takes that path too. Each one used to write `disconnected`,
//! and the daily scorecard counts one drop per such row, so a socket that was
//! down once and redialled ten times read as eleven drops.
//!
//! Only the first close since the last subscribed connection is a
//! `disconnected` row now. Every later one, until the socket is subscribed
//! again, is written as `outage_continued` with the same reason, code and
//! instrument count, so no attempt disappears from `ws_event_audit`.
//!
//! A close caused by a read error names it (`frame_oversize`,
//! `transport_error`) instead of the plain `disconnected`, so a message
//! refused for its size can be told from an ordinary hang-up in the table.

use super::{DhanFeedSocket, ReconnectReason};
use tickvault_common::ws_event_types::WsEventKind;

/// Whether this connection's current outage already has its opening row.
#[derive(Debug, Default)]
pub(super) struct OutageRows {
    open: bool,
}

impl OutageRows {
    /// The kind of the next close row: `Disconnected` opens an outage, and
    /// `OutageContinued` is every close after that until [`Self::recovered`].
    pub(super) fn next_close_kind(&mut self) -> WsEventKind {
        if std::mem::replace(&mut self.open, true) {
            WsEventKind::OutageContinued
        } else {
            WsEventKind::Disconnected
        }
    }

    /// The reason on the next close row: the socket's own read error when that
    /// is what closed it, else the reason the supervisor redials for. Audit
    /// only; nothing decides on it.
    pub(super) fn close_reason<S: DhanFeedSocket>(
        &self,
        redial: ReconnectReason,
        socket: &S,
    ) -> &'static str {
        match (redial, socket.last_close_detail()) {
            (ReconnectReason::Disconnected, Some(detail)) => detail,
            _ => redial.as_str(),
        }
    }

    /// The socket is subscribed again: the next close is a new outage.
    pub(super) fn recovered(&mut self) {
        self.open = false;
    }
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use super::OutageRows;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use tickvault_common::ws_event_types::WsEventKind;

    #[test]
    fn next_close_kind_opens_once_and_recovered_re_arms() {
        let mut outage = OutageRows::default();
        assert_eq!(outage.next_close_kind(), WsEventKind::Disconnected);
        assert_eq!(outage.next_close_kind(), WsEventKind::OutageContinued);
        assert_eq!(outage.next_close_kind(), WsEventKind::OutageContinued);
        outage.recovered();
        assert_eq!(outage.next_close_kind(), WsEventKind::Disconnected);
    }

    /// What one dial does.
    #[derive(Clone, Copy)]
    enum DialScript {
        /// The dial itself fails.
        Refused,
        /// The dial opens; the subscribe write fails.
        SubscribeFails,
        /// Opens, subscribes, then closes with no code after 200 ms.
        DropsLater,
        /// As above, closed by a frame over the size cap.
        OversizeLater,
    }

    /// Plays its script one dial at a time; past the end it stays connected.
    struct ScriptedDials {
        script: VecDeque<DialScript>,
        current: Option<DialScript>,
        closes_at: Option<tokio::time::Instant>,
    }

    impl DhanFeedSocket for ScriptedDials {
        fn connect(
            &mut self,
        ) -> impl std::future::Future<Output = Result<(), SocketFailure>> + Send {
            self.current = self.script.pop_front();
            self.closes_at = matches!(
                self.current,
                Some(DialScript::DropsLater | DialScript::OversizeLater)
            )
            .then(|| tokio::time::Instant::now() + Duration::from_millis(200));
            std::future::ready(if matches!(self.current, Some(DialScript::Refused)) {
                Err(SocketFailure)
            } else {
                Ok(())
            })
        }
        fn last_close_detail(&self) -> Option<&'static str> {
            matches!(self.current, Some(DialScript::OversizeLater)).then_some("frame_oversize")
        }
        fn write_generation(&self) -> u64 {
            1
        }
        fn send_subscribe(&mut self, _batch: &[SubscribeInstrument]) -> WriteTicket {
            let answer = if matches!(self.current, Some(DialScript::SubscribeFails)) {
                Err(SocketFailure)
            } else {
                Ok(())
            };
            WriteTicket::resolved(1, answer)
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
            std::future::ready(None)
        }
        fn take_owed_close(&mut self) -> Option<DisconnectCode> {
            None
        }
    }

    /// Records every lifecycle row and stops the socket when told to.
    #[derive(Default)]
    struct RowSink {
        rows: Mutex<Vec<(WsEventKind, &'static str)>>,
        stop: AtomicBool,
    }

    impl FrameSink for RowSink {
        fn accept(&self, _frame: Bytes) -> FrameSinkOutcome {
            FrameSinkOutcome::Captured
        }
        fn on_lifecycle(&self, kind: WsEventKind, reason: &'static str) {
            if let Ok(mut rows) = self.rows.lock() {
                rows.push((kind, reason));
            }
        }
        fn stop_requested(&self) -> bool {
            self.stop.load(Ordering::Acquire)
        }
    }

    /// Runs `script` for ten minutes of paused time, stops the socket and
    /// returns its rows.
    async fn rows_of(script: Vec<DialScript>) -> Vec<(WsEventKind, &'static str)> {
        let sink = Arc::new(RowSink::default());
        let endpoint = DhanEndpointType::Depth20;
        let slot = ConnectionSlot {
            account: crate::websocket::pool_budget::DhanAccount::Primary,
            endpoint,
            pool_index: 0,
            global_index: endpoint.jitter_base(),
        };
        let guard = SubscribeGuard::try_new(
            endpoint,
            vec![SubscribeInstrument {
                security_id: 1,
                segment: ExchangeSegment::NseFno,
            }],
        )
        .expect("one instrument");
        let task = tokio::spawn(run_connection(
            ScriptedDials {
                script: script.into(),
                current: None,
                closes_at: None,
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
        ));
        tokio::time::sleep(Duration::from_secs(600)).await;
        sink.stop.store(true, Ordering::Release);
        let exit = tokio::time::timeout(Duration::from_secs(120), task)
            .await
            .expect("a stopped socket parks")
            .expect("task");
        assert_eq!(exit, ConnectionExit::Parked(ParkReason::Shutdown));
        std::mem::take(&mut *sink.rows.lock().expect("rows"))
    }

    /// The old loop wrote `disconnected` for all six closes below.
    #[tokio::test(start_paused = true)]
    async fn test_regression_failed_redials_write_one_disconnected_row_per_outage() {
        use WsEventKind::{Connected, DialFailed, DialStarted, Disconnected, OutageContinued};
        let rows = rows_of(vec![
            DialScript::Refused,
            DialScript::Refused,
            DialScript::DropsLater,
            DialScript::Refused,
            DialScript::SubscribeFails,
        ])
        .await;
        assert_eq!(
            rows,
            vec![
                (DialStarted, "begin_dial"),
                // Outage 1: two refused dials.
                (DialFailed, "unknown"),
                (Disconnected, "dial_failed"),
                (DialFailed, "unknown"),
                (OutageContinued, "dial_failed"),
                (Connected, "subscribe_acked"),
                // Outage 2: the drop, a refused redial, a failed subscribe.
                (Disconnected, "disconnected"),
                (DialFailed, "unknown"),
                (OutageContinued, "dial_failed"),
                (OutageContinued, "subscribe_failed"),
                (Connected, "subscribe_acked"),
                // The process stop closes a live socket.
                (Disconnected, "shutdown"),
            ]
        );
    }

    /// The audit row used to say `disconnected` for a refused oversize frame,
    /// the same as for an ordinary hang-up.
    #[tokio::test(start_paused = true)]
    async fn test_regression_close_reason_names_the_read_error_that_closed_the_socket() {
        use WsEventKind::{Connected, DialStarted, Disconnected};
        let rows = rows_of(vec![DialScript::OversizeLater, DialScript::DropsLater]).await;
        assert_eq!(
            rows,
            vec![
                (DialStarted, "begin_dial"),
                (Connected, "subscribe_acked"),
                (Disconnected, "frame_oversize"),
                (Connected, "subscribe_acked"),
                (Disconnected, "disconnected"),
                (Connected, "subscribe_acked"),
                (Disconnected, "shutdown"),
            ]
        );
    }
}
