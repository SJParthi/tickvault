//! The closing auction after an 805 ("too many connections") on the main feed.
//!
//! One 805 in the morning, healed within minutes, used to cancel the whole
//! auction, and a plain reconnect inside the window dropped it.
//!
//! In a test binary of its own: an 805 halts every depth change of the process
//! it is seen in, for good, so beside the unit tests of `pool_supervisor` it
//! would fail each of them that changes a depth contract.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use tickvault_common::types::ExchangeSegment;
use tickvault_core::websocket::pool_budget::{ConnectionSlot, DhanAccount, DhanEndpointType};
use tickvault_core::websocket::pool_supervisor::cas::{CasOutcome, take_cas_replay_halted};
use tickvault_core::websocket::pool_supervisor::{
    ConnectionExit, ConnectionSupervisor, DhanFeedSocket, FrameSink, FrameSinkOutcome,
    LiveSubscriptionCommand, ParkReason, SocketEvent, SocketFailure, SubscribeGuard,
    SubscribeInstrument, TokenRefreshOutcome, TokenRefreshReport, WriteTicket,
    main_feed_overflow_widen_permitted, overflow_episode_poll, rotation_halted,
    run_connection_with_commands,
};
use tickvault_core::websocket::types::DisconnectCode;
use tokio::sync::{mpsc, oneshot};

/// The 805 state belongs to the process, so its tests take turns.
static TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const DAY: u32 = 2026_1224;
const HOUR: Duration = Duration::from_secs(3_600);

#[derive(Default)]
struct Wire {
    connects: usize,
    /// Size of each closing-auction subscribe sent.
    auction: Vec<usize>,
}

/// A socket that accepts everything and closes when the test says so.
struct TestSocket {
    wire: Arc<Mutex<Wire>>,
    closes: mpsc::UnboundedReceiver<Option<DisconnectCode>>,
}

impl TestSocket {
    fn accepted(&self) -> WriteTicket {
        WriteTicket::resolved(self.write_generation(), Ok(()))
    }
}

impl DhanFeedSocket for TestSocket {
    async fn connect(&mut self) -> Result<(), SocketFailure> {
        self.wire.lock().expect("wire").connects += 1;
        Ok(())
    }
    fn write_generation(&self) -> u64 {
        self.wire.lock().expect("wire").connects as u64
    }
    fn send_subscribe(&mut self, _batch: &[SubscribeInstrument]) -> WriteTicket {
        self.accepted()
    }
    fn send_cas_subscribe(&mut self, batch: &[SubscribeInstrument]) -> WriteTicket {
        self.wire.lock().expect("wire").auction.push(batch.len());
        self.accepted()
    }
    fn send_ping(&mut self) -> WriteTicket {
        self.accepted()
    }
    async fn recv(&mut self) -> SocketEvent {
        match self.closes.recv().await {
            Some(code) => SocketEvent::Closed { code },
            None => std::future::pending().await,
        }
    }
    async fn close<F>(&mut self, _on_frame: F) -> Option<DisconnectCode>
    where
        F: FnMut(Bytes) + Send,
    {
        None
    }
    fn take_owed_close(&mut self) -> Option<DisconnectCode> {
        None
    }
}

struct TestSink;

impl FrameSink for TestSink {
    fn accept(&self, _frame: Bytes) -> FrameSinkOutcome {
        FrameSinkOutcome::Captured
    }
}

/// A supervised main-feed connection holding ten instruments.
async fn connection(
    index: u8,
    wire: Arc<Mutex<Wire>>,
    closes: mpsc::UnboundedReceiver<Option<DisconnectCode>>,
    commands: Option<mpsc::Receiver<LiveSubscriptionCommand>>,
) -> ConnectionExit {
    let slot = ConnectionSlot {
        account: DhanAccount::Primary,
        endpoint: DhanEndpointType::MainFeed,
        pool_index: index,
        global_index: index,
    };
    let held = (1..=10)
        .map(|security_id| SubscribeInstrument {
            security_id,
            segment: ExchangeSegment::NseEquity,
        })
        .collect();
    run_connection_with_commands(
        TestSocket { wire, closes },
        ConnectionSupervisor::new(slot, std::time::Instant::now()),
        SubscribeGuard::try_new(DhanEndpointType::MainFeed, held).expect("inside the cap"),
        Arc::new(TestSink),
        |_| async {
            TokenRefreshReport {
                presented: 0,
                outcome: TokenRefreshOutcome::NotAttempted,
            }
        },
        commands,
    )
    .await
}

/// Another main-feed socket is closed by Dhan with 805, and parks.
async fn an_805_on_another_socket() {
    let (close, closes) = mpsc::unbounded_channel();
    close
        .send(Some(DisconnectCode::ExceededActiveConnections))
        .expect("open");
    let exit = connection(3, Arc::default(), closes, None).await;
    assert_eq!(exit, ConnectionExit::Parked(ParkReason::PoolOverflow));
    assert!(rotation_halted());
    assert!(!main_feed_overflow_widen_permitted());
}

/// The overflow episode ends: its wait passed with no main-feed socket left
/// parked, the same verdict a passed probe publishes.
fn the_main_feed_recovers(after: Duration) {
    overflow_episode_poll(std::time::Instant::now() + after, false);
    assert!(main_feed_overflow_widen_permitted());
    assert!(
        rotation_halted(),
        "the depth breaker stays set; the auction must not read it"
    );
}

async fn subscribe_auction(commands: &mpsc::Sender<LiveSubscriptionCommand>) -> CasOutcome {
    let (ack, answer) = oneshot::channel();
    let command = LiveSubscriptionCommand::CasSubscribe {
        instruments: vec![SubscribeInstrument {
            security_id: 1333,
            segment: ExchangeSegment::NseEquity,
        }],
        expires_at: tokio::time::Instant::now() + HOUR,
        session_day_ist: DAY,
        ack: Some(ack),
    };
    assert!(commands.send(command).await.is_ok(), "socket 0 is running");
    answer.await.expect("answered")
}

/// Drops socket 0 and waits until it is dialled again and settled.
async fn reconnect(close: &mpsc::UnboundedSender<Option<DisconnectCode>>, wire: &Mutex<Wire>) {
    let before = wire.lock().expect("wire").connects;
    close.send(None).expect("open");
    while wire.lock().expect("wire").connects == before {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    tokio::time::sleep(Duration::from_secs(5)).await;
}

/// With no 805 to recover from, the poll changes nothing.
#[test]
fn test_overflow_episode_poll_keeps_main_feed_overflow_widen_permitted_without_an_805() {
    let _turn = TURN.blocking_lock();
    let halted = rotation_halted();
    assert!(main_feed_overflow_widen_permitted());
    for window_open in [false, true] {
        overflow_episode_poll(std::time::Instant::now(), window_open);
        assert!(main_feed_overflow_widen_permitted());
        assert_eq!(rotation_halted(), halted);
    }
}

#[tokio::test(start_paused = true)]
async fn test_regression_cas_subscribes_again_after_the_main_feed_recovered_from_an_805() {
    let _turn = TURN.lock().await;
    let wire = Arc::new(Mutex::new(Wire::default()));
    let (close, closes) = mpsc::unbounded_channel();
    let (commands, command_rx) = mpsc::channel(4);
    let socket_0 = tokio::spawn(connection(0, Arc::clone(&wire), closes, Some(command_rx)));

    an_805_on_another_socket().await;
    assert_eq!(
        subscribe_auction(&commands).await,
        CasOutcome::Refused {
            reason: CasOutcome::REASON_HALTED_805
        }
    );
    the_main_feed_recovers(HOUR);
    assert_eq!(
        subscribe_auction(&commands).await,
        CasOutcome::Applied { subscribed: 1 }
    );

    // Socket 0 reconnects inside the window: the set is replayed.
    reconnect(&close, &wire).await;
    assert_eq!(wire.lock().expect("wire").auction, [1, 1]);
    assert!(!take_cas_replay_halted(DAY));

    // A reconnect while a NEW 805 is still being worked out drops the set and
    // says so, once, for the scheduler to subscribe again.
    an_805_on_another_socket().await;
    reconnect(&close, &wire).await;
    assert_eq!(wire.lock().expect("wire").auction, [1, 1], "not replayed");
    assert!(!take_cas_replay_halted(DAY + 1), "another day's note");
    assert!(take_cas_replay_halted(DAY));
    assert!(!take_cas_replay_halted(DAY), "taken once");

    // Dropped for good: the next reconnect has nothing to replay or to report.
    the_main_feed_recovers(HOUR * 2);
    reconnect(&close, &wire).await;
    assert_eq!(wire.lock().expect("wire").auction, [1, 1]);
    assert!(!take_cas_replay_halted(DAY));
    socket_0.abort();
}
