//! Audit PR L1 (2026-10-26): a Dhan disconnect code that arrives as a write
//! fails, or during the close that follows, decides what the socket does next.
//!
//! Before the fix, `await_write` answered a failed write ticket first (biased
//! select) and returned no socket decision, the caller reported
//! `SubscribeFailed`, and `close` erased the owed code. An owed 805 therefore
//! redialled instead of parking (and never set the 805 breaker). These tests
//! live in their own file so `pool_supervisor.rs` stays under its size pin;
//! they are a child of `tests` and use its fakes.

use super::*;

/// A failed subscribe write while a stacked 805 is owed parks the socket for
/// 805 on the first dial; it never redials.
#[tokio::test(start_paused = true)]
async fn test_regression_failed_write_with_an_owed_805_parks() {
    let st = std::sync::Arc::new(Mutex::new(FakeState {
        subscribe_results: VecDeque::from(vec![false]),
        owed_close: Some(DisconnectCode::ExceededActiveConnections),
        ..FakeState::default()
    }));
    let sink = std::sync::Arc::new(RecordingSink::default());
    let guard =
        SubscribeGuard::try_new(DhanEndpointType::MainFeed, instruments(10)).expect("inside cap");

    let exit = run_connection(
        fake(&st),
        sup(DhanEndpointType::MainFeed, 0, t0()),
        guard,
        sink,
        no_refresh(),
    )
    .await;

    assert_eq!(exit, ConnectionExit::Parked(ParkReason::PoolOverflow));
    let s = st.lock().expect("fake state");
    assert_eq!(s.connects, 1, "an owed 805 must never be redialled");
    assert!(s.owed_close.is_none(), "the owed code was taken");
}

/// A failed subscribe write with nothing owed, where the close then reads an
/// 805 during its handshake, also parks: the code the close found replaces
/// the subscribe-failed redial.
#[tokio::test(start_paused = true)]
async fn test_regression_an_805_read_during_the_close_parks() {
    let st = std::sync::Arc::new(Mutex::new(FakeState {
        subscribe_results: VecDeque::from(vec![false]),
        close_code: Some(DisconnectCode::ExceededActiveConnections),
        ..FakeState::default()
    }));
    let sink = std::sync::Arc::new(RecordingSink::default());
    let guard =
        SubscribeGuard::try_new(DhanEndpointType::MainFeed, instruments(10)).expect("inside cap");

    let exit = run_connection(
        fake(&st),
        sup(DhanEndpointType::MainFeed, 0, t0()),
        guard,
        sink,
        no_refresh(),
    )
    .await;

    assert_eq!(exit, ConnectionExit::Parked(ParkReason::PoolOverflow));
    assert_eq!(st.lock().expect("fake state").connects, 1);
}

/// A failed write with nothing owed and nothing read at the close keeps the
/// old behaviour: the subscribe-failed redial.
#[tokio::test(start_paused = true)]
async fn a_failed_write_with_no_code_still_redials() {
    let st = std::sync::Arc::new(Mutex::new(FakeState {
        subscribe_results: VecDeque::from(vec![false]),
        ..FakeState::default()
    }));
    let sink = std::sync::Arc::new(RecordingSink::default());
    let guard =
        SubscribeGuard::try_new(DhanEndpointType::MainFeed, instruments(10)).expect("inside cap");

    let exit = run_connection(
        fake(&st),
        sup(DhanEndpointType::MainFeed, 0, t0()),
        guard,
        sink,
        no_refresh(),
    )
    .await;

    // The script's terminator (810) ends the second connection.
    assert_eq!(exit, ConnectionExit::Parked(ParkReason::FatalDisconnect));
    assert_eq!(st.lock().expect("fake state").connects, 2);
}

/// The late code is fed in only when it changes the decision.
#[test]
fn test_late_close_decision_feeds_only_codes_that_change_the_redial() {
    // No code, or a transient one: the redial already chosen stands.
    let mut s = sup(DhanEndpointType::MainFeed, 0, t0());
    assert_eq!(late_close_decision(&mut s, None, false), None);
    assert_eq!(
        late_close_decision(&mut s, Some(DisconnectCode::InternalServerError), false),
        None
    );
    // 807 in the refresh arm: already refreshing, not fed again.
    assert_eq!(
        late_close_decision(&mut s, Some(DisconnectCode::AccessTokenExpired), true),
        None
    );
    // 807 in the plain redial arm: the supervisor asks for a refresh.
    let decided = late_close_decision(&mut s, Some(DisconnectCode::AccessTokenExpired), false);
    assert!(
        matches!(decided, Some(SupervisorAction::RefreshTokenThenDial { .. })),
        "807 must refresh, got {decided:?}"
    );
    // 806 parks whichever arm found it.
    let mut s = sup(DhanEndpointType::MainFeed, 0, t0());
    assert_eq!(
        late_close_decision(
            &mut s,
            Some(DisconnectCode::DataApiSubscriptionRequired),
            true
        ),
        Some(SupervisorAction::Park {
            reason: ParkReason::FatalDisconnect
        })
    );
}

/// `owed_close_decision` reads nothing and decides nothing when no code is
/// owed, and takes the code when one is.
#[test]
fn test_owed_close_decision_takes_the_owed_code_once() {
    let st = std::sync::Arc::new(Mutex::new(FakeState {
        owed_close: Some(DisconnectCode::DataApiSubscriptionRequired),
        ..FakeState::default()
    }));
    let mut sock = fake(&st);
    let mut s = sup(DhanEndpointType::MainFeed, 0, t0());
    assert_eq!(
        owed_close_decision(&mut sock, &mut s),
        Some(SupervisorAction::Park {
            reason: ParkReason::FatalDisconnect
        })
    );
    let mut s = sup(DhanEndpointType::MainFeed, 0, t0());
    assert_eq!(owed_close_decision(&mut sock, &mut s), None, "taken once");
}

/// Runs a socket holding 10 instruments through `events`; the first close
/// reads `close_code`. Returns the exit and how often it dialled.
async fn run_rejections(
    events: Vec<SocketEvent>,
    close_code: Option<DisconnectCode>,
) -> (ConnectionExit, usize) {
    let st = std::sync::Arc::new(Mutex::new(FakeState {
        recv_events: VecDeque::from(events),
        close_code,
        ..FakeState::default()
    }));
    let guard =
        SubscribeGuard::try_new(DhanEndpointType::MainFeed, instruments(10)).expect("inside cap");
    let exit = run_connection(
        fake(&st),
        sup(DhanEndpointType::MainFeed, 0, t0()),
        guard,
        std::sync::Arc::new(RecordingSink::default()),
        no_refresh(),
    )
    .await;
    let connects = st.lock().expect("fake state").connects;
    (exit, connects)
}

fn rejected(code: DisconnectCode) -> SocketEvent {
    SocketEvent::Closed { code: Some(code) }
}

/// Dhan can say "too many" once per message it refused. The second one, read
/// while closing the same connection, used up the park and the promised one
/// re-dial never happened.
#[tokio::test(start_paused = true)]
async fn test_regression_a_repeated_rejection_on_one_connection_still_redials() {
    for repeated in [
        DisconnectCode::InstrumentsExceedLimit,
        DisconnectCode::InvalidSecurityId,
    ] {
        let (exit, connects) = run_rejections(
            vec![rejected(DisconnectCode::InstrumentsExceedLimit)],
            Some(repeated),
        )
        .await;
        assert_eq!(connects, 2, "the one re-dial happens");
        // The script's terminator (810) ends the second connection.
        assert_eq!(exit, ConnectionExit::Parked(ParkReason::FatalDisconnect));
    }
}

/// A rejection on the SECOND connection still parks: the re-dial stays one.
#[tokio::test(start_paused = true)]
async fn a_rejection_on_the_next_connection_parks() {
    let (exit, connects) = run_rejections(
        vec![
            rejected(DisconnectCode::InstrumentsExceedLimit),
            rejected(DisconnectCode::InstrumentsExceedLimit),
        ],
        None,
    )
    .await;
    assert_eq!(connects, 2);
    assert_eq!(
        exit,
        ConnectionExit::Parked(ParkReason::SubscriptionRejected)
    );
}

/// A worse code read while closing after a rejection still decides.
#[tokio::test(start_paused = true)]
async fn an_805_read_after_a_rejection_still_parks() {
    let (exit, connects) = run_rejections(
        vec![rejected(DisconnectCode::InstrumentsExceedLimit)],
        Some(DisconnectCode::ExceededActiveConnections),
    )
    .await;
    assert_eq!(connects, 1);
    assert_eq!(exit, ConnectionExit::Parked(ParkReason::PoolOverflow));
}

/// Tops up a socket holding 250 instruments with 400 more and closes it with
/// `code` in the gap after the first of the four top-up messages.
async fn run_topup_closed_by(code: DisconnectCode) -> (ExtendOutcome, usize) {
    let st = std::sync::Arc::new(Mutex::new(FakeState {
        recv_events: VecDeque::from(vec![rejected(code)]),
        recv_after_subscribes: VecDeque::from(vec![4]),
        ..FakeState::default()
    }));
    let guard =
        SubscribeGuard::try_new(DhanEndpointType::MainFeed, instruments(250)).expect("inside cap");
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    let (ack_tx, mut ack_rx) = tokio::sync::oneshot::channel();
    tx.send(LiveSubscriptionCommand::Extend {
        more: instruments_from(250, 400),
        ack: Some(ack_tx),
    })
    .await
    .expect("channel open");
    drop(tx);
    let _exit = run_connection_with_commands(
        fake(&st),
        sup(DhanEndpointType::MainFeed, 0, t0()),
        guard,
        std::sync::Arc::new(RecordingSink::default()),
        no_refresh(),
        Some(rx),
    )
    .await;
    let outcome = ack_rx.try_recv().expect("the top-up is answered");
    let subscribes = st.lock().expect("fake state").subscribes;
    (outcome, subscribes)
}

/// A socket that closes for good part-way through a top-up holds none of it,
/// so the caller offers the set to another socket. It used to answer `Held`.
#[tokio::test(start_paused = true)]
async fn test_regression_a_topup_on_a_socket_that_parks_for_good_is_handed_back() {
    let (outcome, subscribes) =
        run_topup_closed_by(DisconnectCode::DataApiSubscriptionRequired).await;
    assert_eq!(subscribes, 3 + 1, "the close landed inside the top-up");
    assert_eq!(outcome, ExtendOutcome::Refused);
    // A first 804 redials and an 805 comes back through the probe: `Held`.
    for code in [
        DisconnectCode::InstrumentsExceedLimit,
        DisconnectCode::ExceededActiveConnections,
    ] {
        let (outcome, _) = run_topup_closed_by(code).await;
        assert_eq!(outcome, ExtendOutcome::Held, "{code:?}");
    }
}

#[test]
fn test_interrupted_outcome_takes_the_added_set_back_only_from_a_parked_socket() {
    let mut guard =
        SubscribeGuard::try_new(DhanEndpointType::MainFeed, instruments(10)).expect("inside cap");
    assert_eq!(
        topup_audit::interrupted_outcome(&mut guard, 4, false),
        ExtendOutcome::Held
    );
    assert_eq!(guard.len(), 10);
    assert_eq!(
        topup_audit::interrupted_outcome(&mut guard, 4, true),
        ExtendOutcome::Refused
    );
    assert_eq!(guard.len(), 4);
}
