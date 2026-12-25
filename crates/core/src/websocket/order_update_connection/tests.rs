//! In-memory transports drive the real login/read lifecycle. No socket, TLS,
//! credential provider, recorder singleton or external service is involved.

#[cfg(test)]
mod tests {
    use std::io;
    use std::pin::Pin;
    use std::sync::atomic::AtomicBool;
    use std::task::{Context, Poll};

    use futures_util::FutureExt;
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
    use tokio::sync::Notify;
    use tokio_tungstenite::WebSocketStream;
    use tokio_tungstenite::tungstenite::protocol::Role;

    use super::super::*;

    #[derive(Clone, Default)]
    struct SessionProbe {
        active: Arc<metrics::atomics::AtomicU64>,
        login_polled: Arc<AtomicBool>,
        authenticated: Arc<AtomicBool>,
        read_entered: Arc<Notify>,
    }

    impl SessionProbe {
        fn active(&self) -> f64 {
            f64::from_bits(self.active.load(Ordering::SeqCst))
        }
    }

    #[derive(Clone, Copy)]
    enum WriteOutcome {
        Accept,
        Error,
        Pending,
        Panic,
    }

    #[derive(Clone, Copy)]
    enum ReadOutcome {
        Pending,
        Close,
        Error,
        Panic,
    }

    struct SessionIo {
        probe: SessionProbe,
        write: WriteOutcome,
        read: ReadOutcome,
    }

    impl AsyncRead for SessionIo {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
            buffer: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            assert_eq!(
                self.probe.active(),
                1.0,
                "socket must report active during reads"
            );
            self.probe.read_entered.notify_one();
            match self.read {
                ReadOutcome::Pending => Poll::Pending,
                ReadOutcome::Close => {
                    // A real unmasked, empty WebSocket Close frame from the peer.
                    buffer.put_slice(&[0x88, 0x00]);
                    self.read = ReadOutcome::Pending;
                    Poll::Ready(Ok(()))
                }
                ReadOutcome::Error => Poll::Ready(Err(io::ErrorKind::ConnectionReset.into())),
                ReadOutcome::Panic => panic!("synthetic read unwind"),
            }
        }
    }

    impl AsyncWrite for SessionIo {
        fn poll_write(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            buffer: &[u8],
        ) -> Poll<io::Result<usize>> {
            assert_eq!(
                self.probe.active(),
                1.0,
                "connected socket must report active during login"
            );
            self.probe.login_polled.store(true, Ordering::SeqCst);
            match self.write {
                WriteOutcome::Accept => Poll::Ready(Ok(buffer.len())),
                WriteOutcome::Error => Poll::Ready(Err(io::ErrorKind::BrokenPipe.into())),
                WriteOutcome::Pending => Poll::Pending,
                WriteOutcome::Panic => panic!("synthetic login unwind"),
            }
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    async fn run_session(
        probe: SessionProbe,
        write: WriteOutcome,
        read: ReadOutcome,
    ) -> Result<(), OrderUpdateConnectionError> {
        let active =
            metrics::Gauge::from_arc(Arc::<metrics::atomics::AtomicU64>::clone(&probe.active));
        let authenticated = Arc::clone(&probe.authenticated);
        let stream = WebSocketStream::from_raw_socket(
            SessionIo { probe, write, read },
            Role::Client,
            Some(order_update_websocket_config()),
        )
        .await;
        let (orders, _receiver) = broadcast::channel(1);
        let mut stable = false;
        let mut outage = OrderOutage::default();
        listen_on_connected_order_stream(
            stream,
            active,
            OrderUpdateSession {
                client_id: "fixture-client",
                access_token: "fixture-token",
                order_sender: &orders,
                wal_spill: None,
                authenticated_signal: None,
                authenticated_latch: Some(&authenticated),
                notifier: None,
                failures_before_attempt: 0,
                stability_reached: &mut stable,
                connect_row: ConnectRow::new(&mut outage, None, 0),
                test_watchdog_notify: None,
            },
        )
        .await
    }

    // Regression: 2026-10-31 — login send's early `?` left the active gauge at one.
    #[tokio::test]
    async fn test_regression_order_update_active_gauge_login_send_error() {
        let probe = SessionProbe::default();
        let result = run_session(probe.clone(), WriteOutcome::Error, ReadOutcome::Pending).await;
        assert!(matches!(result, Err(OrderUpdateConnectionError::Send(_))));
        assert!(probe.login_polled.load(Ordering::SeqCst));
        assert_eq!(
            probe.active(),
            0.0,
            "failed login must clear the active gauge"
        );
    }

    // Regression: 2026-10-31 — dropping a login that cannot finish left active=1.
    // The caller may cancel before the connection's own deadline.
    #[tokio::test(start_paused = true)]
    async fn test_regression_order_update_active_gauge_login_timeout() {
        let probe = SessionProbe::default();
        let result = time::timeout(
            Duration::from_secs(1),
            run_session(probe.clone(), WriteOutcome::Pending, ReadOutcome::Pending),
        )
        .await;
        assert!(result.is_err());
        assert!(probe.login_polled.load(Ordering::SeqCst));
        assert_eq!(
            probe.active(),
            0.0,
            "timed-out login must clear the active gauge"
        );

        let login = run_session(probe.clone(), WriteOutcome::Pending, ReadOutcome::Pending);
        tokio::pin!(login);
        assert!(login.as_mut().now_or_never().is_none());
        let timer_tick = Duration::from_millis(1);
        time::advance(DIAL_TIMEOUT - timer_tick).await;
        assert!(login.as_mut().now_or_never().is_none());
        assert_eq!(probe.active(), 1.0);
        time::advance(timer_tick + timer_tick).await;
        let result = login
            .now_or_never()
            .expect("a blocked login must return through the reconnect error path");
        assert!(matches!(
            result,
            Err(OrderUpdateConnectionError::LoginSendTimeout)
        ));
        assert_eq!(probe.active(), 0.0);
        assert!(!probe.authenticated.load(Ordering::SeqCst));
        assert!(probe.read_entered.notified().now_or_never().is_none());
    }

    // Regression: 2026-10-31 — aborting a connected read task bypassed manual resets.
    #[tokio::test]
    async fn test_regression_order_update_active_gauge_task_abort() {
        let probe = SessionProbe::default();
        let task = tokio::spawn(run_session(
            probe.clone(),
            WriteOutcome::Accept,
            ReadOutcome::Pending,
        ));
        time::timeout(Duration::from_secs(1), probe.read_entered.notified())
            .await
            .expect("session must reach its read loop");
        assert_eq!(probe.active(), 1.0);
        task.abort();
        assert!(
            task.await
                .expect_err("aborted session must be cancelled")
                .is_cancelled()
        );
        assert_eq!(
            probe.active(),
            0.0,
            "cancelled session must clear the active gauge"
        );
    }

    // Regression: 2026-10-31 — unwinding login/read paths bypassed manual resets.
    // Production panic=abort terminates the process and does not run destructors.
    #[cfg(panic = "unwind")]
    #[tokio::test]
    async fn test_regression_order_update_active_gauge_unwind() {
        for (write, read) in [
            (WriteOutcome::Panic, ReadOutcome::Pending),
            (WriteOutcome::Accept, ReadOutcome::Panic),
        ] {
            let probe = SessionProbe::default();
            let result = std::panic::AssertUnwindSafe(run_session(probe.clone(), write, read))
                .catch_unwind()
                .await;
            assert!(result.is_err(), "fixture must exercise unwinding");
            assert!(probe.login_polled.load(Ordering::SeqCst));
            assert_eq!(
                probe.active(),
                0.0,
                "unwound session must clear the active gauge"
            );
        }
    }

    // The outer reconnect loop awaits each session before starting the next one.
    // Reuse one gauge across clean closes, read failure, login failure and recovery.
    #[tokio::test]
    async fn test_regression_order_update_active_gauge_sequential_sessions() {
        let probe = SessionProbe::default();
        for (write, read, expected) in [
            (WriteOutcome::Accept, ReadOutcome::Close, "clean"),
            (WriteOutcome::Accept, ReadOutcome::Error, "read"),
            (WriteOutcome::Error, ReadOutcome::Pending, "login"),
            (WriteOutcome::Accept, ReadOutcome::Close, "clean"),
        ] {
            probe.login_polled.store(false, Ordering::SeqCst);
            let result = run_session(probe.clone(), write, read).await;
            match expected {
                "clean" => assert!(result.is_ok()),
                "read" => assert!(matches!(result, Err(OrderUpdateConnectionError::Read(_)))),
                "login" => assert!(matches!(result, Err(OrderUpdateConnectionError::Send(_)))),
                _ => unreachable!("fixed fixture cases"),
            }
            assert!(probe.login_polled.load(Ordering::SeqCst));
            assert_eq!(
                probe.active(),
                0.0,
                "previous session must be inactive before reconnect"
            );
        }
    }

    struct RawFramesIo {
        inbound: Vec<u8>,
        offset: usize,
    }

    impl AsyncRead for RawFramesIo {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
            buffer: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            if self.offset < self.inbound.len() {
                let remaining = &self.inbound[self.offset..];
                let to_copy = remaining.len().min(buffer.remaining());
                buffer.put_slice(&remaining[..to_copy]);
                self.offset += to_copy;
                Poll::Ready(Ok(()))
            } else {
                Poll::Pending
            }
        }
    }

    impl AsyncWrite for RawFramesIo {
        fn poll_write(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            buffer: &[u8],
        ) -> Poll<io::Result<usize>> {
            Poll::Ready(Ok(buffer.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[derive(Clone, Default)]
    struct TestLogBuf(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for TestLogBuf {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if let Ok(mut g) = self.0.lock() {
                g.extend_from_slice(bytes);
            }
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl TestLogBuf {
        fn text(&self) -> String {
            String::from_utf8_lossy(
                &self
                    .0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            )
            .into_owned()
        }
    }

    async fn run_raw_frames_session(
        inbound: Vec<u8>,
        wal_spill: Option<&Arc<WsFrameSpill>>,
    ) -> Result<(), OrderUpdateConnectionError> {
        run_raw_frames_session_audited(inbound, wal_spill, None).await
    }

    async fn run_raw_frames_session_audited(
        inbound: Vec<u8>,
        wal_spill: Option<&Arc<WsFrameSpill>>,
        ws_audit_tx: Option<
            &tokio::sync::mpsc::Sender<tickvault_common::ws_event_types::WsEventAuditRow>,
        >,
    ) -> Result<(), OrderUpdateConnectionError> {
        let active = metrics::Gauge::noop();
        let stream = WebSocketStream::from_raw_socket(
            RawFramesIo { inbound, offset: 0 },
            Role::Client,
            Some(order_update_websocket_config()),
        )
        .await;
        let (orders, _receiver) = broadcast::channel(4);
        let mut stable = false;
        let mut outage = OrderOutage::default();
        listen_on_connected_order_stream(
            stream,
            active,
            OrderUpdateSession {
                client_id: "fixture-client",
                access_token: "fixture-token",
                order_sender: &orders,
                wal_spill,
                authenticated_signal: None,
                authenticated_latch: None,
                notifier: None,
                failures_before_attempt: 0,
                stability_reached: &mut stable,
                connect_row: ConnectRow::new(&mut outage, ws_audit_tx, 0),
                test_watchdog_notify: None,
            },
        )
        .await
    }

    #[tokio::test]
    async fn test_wal_spill_queued_silent_and_dropped_emits_ws_spill_02() {
        let wal_dir = std::env::temp_dir().join(format!(
            "tv-order-ws-spill-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0),
        ));
        let _ = std::fs::remove_dir_all(&wal_dir);
        std::fs::create_dir_all(&wal_dir).expect("create temp wal dir");

        let payload =
            br#"{"Data":{"OrderNo":"1124091136546","Status":"Pending","SecurityId":"14366"}}"#;
        let mut text_then_close = Vec::with_capacity(2 + payload.len() + 2);
        text_then_close.push(0x81);
        text_then_close.push(payload.len() as u8);
        text_then_close.extend_from_slice(payload);
        text_then_close.extend_from_slice(&[0x88, 0x00]);

        let spill = Arc::new(WsFrameSpill::new(&wal_dir).expect("start WsFrameSpill"));

        // Queued (Spilled): MUST NOT emit WS-SPILL-02 order_update_wal error.
        crate::test_support::keep_callsite_interest_shared();
        let queued_logs = TestLogBuf::default();
        let queued_writer = queued_logs.clone();
        let queued_sub = tracing_subscriber::fmt()
            .with_writer(move || queued_writer.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::DEBUG)
            .finish();
        let queued_res = {
            let _guard = tracing::subscriber::set_default(queued_sub);
            run_raw_frames_session(text_then_close.clone(), Some(&spill)).await
        };
        assert!(queued_res.is_ok(), "queued session closed cleanly");
        let queued_out = queued_logs.text();
        assert!(
            !queued_out.contains("order_update_wal"),
            "Spilled frame must not log order_update_wal drop error: {queued_out}"
        );
        assert!(
            !queued_out.contains("WAL spill dropped OrderUpdate frame"),
            "Spilled frame must not log WS-SPILL-02 drop message: {queued_out}"
        );

        // Shut down the WAL writer so append_with_seq returns AppendOutcome::Dropped.
        let _ = spill.shutdown(Duration::from_secs(5));

        let dropped_logs = TestLogBuf::default();
        let dropped_writer = dropped_logs.clone();
        let dropped_sub = tracing_subscriber::fmt()
            .with_writer(move || dropped_writer.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::DEBUG)
            .finish();
        let dropped_res = {
            let _guard = tracing::subscriber::set_default(dropped_sub);
            run_raw_frames_session(text_then_close, Some(&spill)).await
        };
        assert!(dropped_res.is_ok(), "dropped-spill session closed cleanly");
        let dropped_out = dropped_logs.text();
        assert!(
            dropped_out.contains("WS-SPILL-02")
                && dropped_out.contains("order_update_wal")
                && dropped_out.contains("WAL spill dropped OrderUpdate frame"),
            "Dropped WAL append must emit coded WS-SPILL-02 error from order_update_wal: {dropped_out}"
        );

        let _ = std::fs::remove_dir_all(&wal_dir);
    }

    fn text_frame(payload: &str) -> Vec<u8> {
        let mut frame = vec![0x81, u8::try_from(payload.len()).expect("short frame")];
        frame.extend_from_slice(payload.as_bytes());
        frame
    }

    /// The come-back row waits for a proven login: a real order frame proves
    /// it, a refusal (a Close, or an error text) and a ping do not.
    #[tokio::test]
    async fn test_regression_only_a_proven_login_writes_the_connect_row() {
        let order = text_frame(
            r#"{"Data":{"OrderNo":"1124091136546","Status":"Pending","SecurityId":"14366"}}"#,
        );
        for (inbound, proven) in [
            (vec![0x88, 0x00], false),
            (vec![0x89, 0x00, 0x88, 0x00], false),
            (
                text_frame(r#"{"status":"failed","message":"Invalid Token"}"#),
                false,
            ),
            ([order.clone(), order, vec![0x88, 0x00]].concat(), true),
        ] {
            let (tx, mut rx) = tokio::sync::mpsc::channel(4);
            // A session that never ends is a wrong fixture, not a pass.
            let ended = time::timeout(
                Duration::from_secs(5),
                run_raw_frames_session_audited(inbound, None, Some(&tx)),
            )
            .await;
            assert!(ended.is_ok(), "the session ends");
            let rows: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok())
                .map(|row| row.event_kind)
                .collect();
            let expected = if proven {
                vec![tickvault_common::ws_event_types::WsEventKind::Connected]
            } else {
                Vec::new()
            };
            assert_eq!(rows, expected);
        }
    }

    #[tokio::test]
    async fn test_raw_ping_then_close_emits_ping_debug_log() {
        crate::test_support::keep_callsite_interest_shared();
        let logs = TestLogBuf::default();
        let writer = logs.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::DEBUG)
            .finish();
        // Raw unmasked WebSocket Ping [0x89, 0x00] followed by Close [0x88, 0x00].
        let result = {
            let _guard = tracing::subscriber::set_default(subscriber);
            run_raw_frames_session(vec![0x89, 0x00, 0x88, 0x00], None).await
        };
        assert!(result.is_ok(), "Ping + Close session must end cleanly");
        let out = logs.text();
        assert!(
            out.contains("order update WebSocket ping received"),
            "Message::Ping arm must emit debug ping log: {out}"
        );
        assert!(
            out.contains("order update WebSocket close frame received"),
            "Message::Close arm must emit info close log: {out}"
        );
    }
}
