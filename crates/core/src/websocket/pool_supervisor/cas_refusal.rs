//! An 806 that answers the closing-auction request costs the auction, not the
//! normal prices (scope lock "2026-12-25", row 9).
//!
//! 806 ("Data APIs not subscribed") closes a socket for good on its first
//! strike. The auction needs a plan of its own, so when that plan lapses the
//! 15:30 request alone can draw the 806, on the socket that also carries the
//! indices and stock spots. So an 806 on a socket whose CURRENT connection has
//! been asked for the auction redials that socket once, and its replay carries
//! the normal set only. An 806 at any other time, or a second one, parks.
//!
//! The day is then published for the app, which keeps it on disk and does not
//! ask again until the owner confirms the plan.
//!
//! Cold: one compare per disconnect, two stores per request. O(1).

use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Instant;

use tickvault_common::error_code::ErrorCode;
use tokio::sync::Notify;
use tracing::warn;

use super::super::{ConnectionSupervisor, ReconnectReason, SupervisorAction};
use crate::websocket::types::DisconnectCode;

/// IST day (`YYYYMMDD`) of the newest auction request answered with 806.
static PLAN_REFUSED_DAY: AtomicU32 = AtomicU32::new(0);

/// Wakes [`cas_plan_refusal_signalled`]; a refusal nobody waits for is kept.
static PLAN_REFUSED: Notify = Notify::const_new();

/// Waits for a closing-auction request answered with 806 and returns its
/// session day (IST `YYYYMMDD`). Two refusals before a call read as one, the
/// newest.
pub async fn cas_plan_refusal_signalled() -> u32 {
    PLAN_REFUSED.notified().await;
    PLAN_REFUSED_DAY.load(Ordering::Acquire)
}

/// What one supervisor knows about the auction request on its socket.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(in crate::websocket::pool_supervisor) struct AuctionOnSocket {
    /// Session day of the request sent on the current connection, 0 if none.
    requested_day: u32,
    /// Whether this slot has spent its one redial. Never reset.
    redial_used: bool,
    /// Whether that redial is what this connection is being closed for.
    redialling: bool,
}

impl AuctionOnSocket {
    /// A request for the auction is about to go out on this connection.
    pub(in crate::websocket::pool_supervisor) fn note_requested(&mut self, session_day_ist: u32) {
        self.requested_day = session_day_ist;
    }

    /// The auction set is off this socket: given back, or a new connection.
    pub(in crate::websocket::pool_supervisor) fn note_gone(&mut self) {
        self.requested_day = 0;
        self.redialling = false;
    }
}

impl ConnectionSupervisor {
    /// The one redial of a socket whose auction request was answered with 806,
    /// or `None` for every other close, which keeps its usual decision.
    pub(in crate::websocket::pool_supervisor) fn redial_after_auction_refusal(
        &mut self,
        code: Option<DisconnectCode>,
        now: Instant,
    ) -> Option<SupervisorAction> {
        let day = self.auction.requested_day;
        if code != Some(DisconnectCode::DataApiSubscriptionRequired) || day == 0 {
            return None;
        }
        self.auction.note_gone();
        PLAN_REFUSED_DAY.store(day, Ordering::Release);
        PLAN_REFUSED.notify_one();
        if self.auction.redial_used {
            return None;
        }
        self.auction.redial_used = true;
        self.auction.redialling = true;
        warn!(
            code = ErrorCode::WsGapDisconnectClassification.code_str(),
            endpoint = self.slot.endpoint.as_str(),
            pool_index = self.slot.pool_index,
            session_day_ist = day,
            "Dhan answered the closing-auction request with 806 (plan not active). Redialling \
             this socket once with its normal instruments only; another 806 parks it."
        );
        Some(self.schedule_redial(ReconnectReason::Disconnected, now))
    }

    /// Whether `code` is the same refusal said again on the connection already
    /// being closed for it. The request goes out as several messages and each
    /// can be refused; fed in, the second one would park the socket whose one
    /// redial was just promised. The next dial ends this.
    pub(in crate::websocket::pool_supervisor) fn repeats_auction_refusal(
        &self,
        code: DisconnectCode,
    ) -> bool {
        self.auction.redialling && code == DisconnectCode::DataApiSubscriptionRequired
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::websocket::pool_budget::{ConnectionSlot, DhanAccount, DhanEndpointType};
    use crate::websocket::pool_supervisor::late_close::late_close_decision;
    use crate::websocket::pool_supervisor::{ConnEvent, ParkReason};

    const REFUSED: Option<DisconnectCode> = Some(DisconnectCode::DataApiSubscriptionRequired);
    const DAY: u32 = 2027_0108;

    fn live(now: Instant) -> ConnectionSupervisor {
        let slot = ConnectionSlot {
            account: DhanAccount::Primary,
            endpoint: DhanEndpointType::MainFeed,
            pool_index: 0,
            global_index: 0,
        };
        let mut sup = ConnectionSupervisor::new(slot, now);
        connect(&mut sup, now);
        sup
    }

    fn connect(sup: &mut ConnectionSupervisor, now: Instant) {
        for event in [
            ConnEvent::BeginDial,
            ConnEvent::DialSucceeded,
            ConnEvent::SubscribeAcked,
        ] {
            let _ = sup.on_event(event, now);
        }
    }

    fn close(sup: &mut ConnectionSupervisor, code: Option<DisconnectCode>) -> SupervisorAction {
        sup.on_event(ConnEvent::Disconnected { code }, Instant::now())
    }

    const PARKED: SupervisorAction = SupervisorAction::Park {
        reason: ParkReason::FatalDisconnect,
    };

    #[test]
    fn test_an_806_redials_only_while_the_auction_is_on_this_connection() {
        let now = Instant::now();
        // Never asked.
        assert_eq!(close(&mut live(now), REFUSED), PARKED);
        // Asked, then given back.
        let mut sup = live(now);
        sup.auction.note_requested(DAY);
        sup.auction.note_gone();
        assert_eq!(close(&mut sup, REFUSED), PARKED);
        // Asked on the connection before this one.
        let mut sup = live(now);
        sup.auction.note_requested(DAY);
        connect(&mut sup, now);
        assert_eq!(close(&mut sup, REFUSED), PARKED);
        // Another fatal code while it is on.
        let mut sup = live(now);
        sup.auction.note_requested(DAY);
        assert_eq!(
            close(&mut sup, Some(DisconnectCode::ClientIdInvalid)),
            PARKED
        );
    }

    #[test]
    fn test_an_806_on_the_auction_redials_once_per_slot() {
        let now = Instant::now();
        let mut sup = live(now);
        sup.auction.note_requested(DAY);
        assert!(matches!(
            close(&mut sup, REFUSED),
            SupervisorAction::SleepThenDial { .. }
        ));
        assert!(!sup.respawn_used(), "the 804 respawn is not spent");
        connect(&mut sup, now);
        // Even asked for again, which the day's breaker already refuses.
        sup.auction.note_requested(DAY);
        assert_eq!(close(&mut sup, REFUSED), PARKED);
    }

    /// The 15:30 request is several messages, and Dhan can refuse each one. A
    /// second 806 read while that same connection closes must not take back
    /// the redial; a worse code still decides, and so does the next connection.
    #[test]
    fn test_regression_a_repeated_806_on_the_closing_connection_keeps_the_redial() {
        let now = Instant::now();
        let refused_once = || {
            let mut sup = live(now);
            sup.auction.note_requested(DAY);
            assert!(matches!(
                close(&mut sup, REFUSED),
                SupervisorAction::SleepThenDial { .. }
            ));
            sup
        };
        let mut sup = refused_once();
        assert_eq!(late_close_decision(&mut sup, REFUSED, false), None);
        connect(&mut sup, now);
        assert_eq!(late_close_decision(&mut sup, REFUSED, false), Some(PARKED));

        let worse = Some(DisconnectCode::ClientIdInvalid);
        assert_eq!(
            late_close_decision(&mut refused_once(), worse, false),
            Some(PARKED)
        );

        // Closed for another reason first: the 806 found late is the first one.
        let mut sup = live(now);
        sup.auction.note_requested(DAY);
        let _ = close(&mut sup, None);
        assert!(matches!(
            late_close_decision(&mut sup, REFUSED, false),
            Some(SupervisorAction::SleepThenDial { .. })
        ));
    }
}
