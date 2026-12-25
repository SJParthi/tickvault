//! What a disconnect code found while a socket is being closed, or owed by a
//! failed write, decides about its next step (audit PR L1, 2026-10-26; moved
//! out of `pool_supervisor.rs` 2026-12-24). Cold: once per close. O(1).

use std::time::Instant;

use super::{
    ConnEvent, ConnectionSupervisor, DhanFeedSocket, DisconnectClass, ParkReason, SupervisorAction,
    classify_disconnect,
};
use crate::websocket::types::DisconnectCode;

/// A disconnect code the close found AFTER the supervisor had already chosen
/// a redial (audit PR L1, 2026-10-26).
///
/// A transient code changes nothing (the redial already chosen is right), so
/// it is not fed in: that would count the reconnect twice. Every other class
/// (805 park, 806/810 park, 807/809 token refresh, 808, 804) changes what the
/// socket must do next, so the supervisor classifies it and its answer
/// replaces the redial. `already_refreshing` (the token-refresh arm) also
/// skips 807/809, which would only schedule the same refresh again.
///
/// A rejection (804, 811-814) of a connection that was already closed for one
/// is the same refusal said again (2026-12-24): one top-up or closing-auction
/// request is several messages, and each can be refused. Fed in, it spent the
/// park on a connection whose one re-dial had just been promised, so the
/// socket never came back. `BeginDial` clears the recorded code, so a
/// rejection on the NEXT connection still parks. The same goes for an 806 that
/// repeats the refused closing-auction request (scope lock 2026-12-25). O(1).
pub(super) fn late_close_decision(
    supervisor: &mut ConnectionSupervisor,
    code: Option<DisconnectCode>,
    already_refreshing: bool,
) -> Option<SupervisorAction> {
    let code = code?;
    match classify_disconnect(Some(code)) {
        DisconnectClass::Transient => return None,
        DisconnectClass::TokenStale if already_refreshing => return None,
        DisconnectClass::SubscriptionRejected if closed_for_a_rejection(supervisor) => return None,
        DisconnectClass::Fatal if supervisor.repeats_auction_refusal(code) => return None,
        _ => {}
    }
    let action = supervisor.on_event(ConnEvent::Disconnected { code: Some(code) }, Instant::now());
    (action != SupervisorAction::Continue).then_some(action)
}

/// Whether this connection was already closed for a subscription rejection.
fn closed_for_a_rejection(supervisor: &ConnectionSupervisor) -> bool {
    supervisor.last_disconnect_code().is_some_and(|code| {
        classify_disconnect(Some(DisconnectCode::from_u16(code)))
            == DisconnectClass::SubscriptionRejected
    })
}

/// The decision an OWED disconnect code makes after a failed write (audit
/// PR L1, 2026-10-26). `None` when nothing is owed or the supervisor keeps
/// going. O(1), no read, no wait.
pub(super) fn owed_close_decision<S: DhanFeedSocket>(
    socket: &mut S,
    supervisor: &mut ConnectionSupervisor,
) -> Option<SupervisorAction> {
    let code = socket.take_owed_close()?;
    let action = supervisor.on_event(ConnEvent::Disconnected { code: Some(code) }, Instant::now());
    (action != SupervisorAction::Continue).then_some(action)
}

/// Whether `action` closes this socket with nothing left that redials it. An
/// 805 park is not that: the overflow probe brings the socket back, and its
/// replay carries the whole set. O(1).
pub(super) fn parked_for_good(action: &SupervisorAction) -> bool {
    matches!(action, SupervisorAction::Park { reason } if *reason != ParkReason::PoolOverflow)
}
