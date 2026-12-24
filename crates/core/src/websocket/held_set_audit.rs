//! Which contracts each market-data socket holds, handed to the audit
//! consumer (2026-12-24).
//!
//! `feed_gap_audit` says a socket held 4,940 contracts when it went dark, not
//! which ones, so nobody could ask "was this one contract blind at 10:02?".
//! Every change to what a socket holds now hands its whole current set to the
//! app, which writes one `ws_event_audit` row per contract that arrived on or
//! left that socket.
//!
//! Per confirmed subscribe or in-place change, never per frame: one copy of
//! the set (at most 5,000 instruments) and one `try_send`, which never waits.
//! Unset (tests, benches, a lane without the forwarder) it does nothing. A
//! refused hand-off is counted and logged once per episode; the next change
//! carries the whole set again, so the record heals itself.

use std::sync::OnceLock;
use std::time::Instant;

use tickvault_common::error_code::ErrorCode;
use tokio::sync::mpsc;
use tracing::error;

use super::audit_drop_latch::DropLatch;
use super::pool_budget::{ConnectionSlot, DhanEndpointType};
use super::pool_supervisor::{SubscribeGuard, SubscribeInstrument};

/// Counter: held-set hand-offs the bounded channel refused. Local `/metrics`.
pub const HELD_SET_AUDIT_DROPPED_METRIC: &str = "tv_ws_held_set_audit_dropped_total";

/// Everything one socket holds right after a change, by its global index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldSetEvent {
    /// Which endpoint's pool the socket belongs to.
    pub endpoint: DhanEndpointType,
    /// The socket's global connection index, as on every audit row.
    pub connection_index: u8,
    /// When the change was confirmed (monotonic; the app turns it into IST).
    pub at: Instant,
    /// The whole set, by composite `(security_id, segment)`.
    pub instruments: Vec<SubscribeInstrument>,
}

static HELD_SET_TX: OnceLock<mpsc::Sender<HeldSetEvent>> = OnceLock::new();
static DROPS: DropLatch = DropLatch::new();

/// Installs the process's held-set channel. `false` when one is already
/// installed (the first one stays).
pub fn install_held_set_audit(tx: mpsc::Sender<HeldSetEvent>) -> bool {
    metrics::counter!(HELD_SET_AUDIT_DROPPED_METRIC).increment(0);
    HELD_SET_TX.set(tx).is_ok()
}

/// Hands `slot`'s current set to the installed channel, if any. O(held), once
/// per confirmed change; never blocks and never awaits.
pub(crate) fn publish_held_set(slot: ConnectionSlot, guard: &SubscribeGuard) {
    if let Some(tx) = HELD_SET_TX.get() {
        let _delivered = send_held_set(tx, slot, guard);
    }
}

fn send_held_set(
    tx: &mpsc::Sender<HeldSetEvent>,
    slot: ConnectionSlot,
    guard: &SubscribeGuard,
) -> bool {
    // O(1) EXEMPT: begin — one copy of the held set per confirmed subscribe
    let mut instruments = Vec::with_capacity(guard.len());
    for batch in guard.batches_from(0) {
        instruments.extend_from_slice(batch);
    }
    // O(1) EXEMPT: end
    let sent = tx
        .try_send(HeldSetEvent {
            endpoint: slot.endpoint,
            connection_index: slot.global_index,
            at: Instant::now(),
            instruments,
        })
        .is_ok();
    if sent {
        let _recovered = DROPS.on_ok();
        return true;
    }
    metrics::counter!(HELD_SET_AUDIT_DROPPED_METRIC).increment(1);
    if DROPS.on_drop() {
        error!(
            code = ErrorCode::AuditWs01EventWriteFailed.code_str(),
            source = "held_set_audit_dropped",
            endpoint = slot.endpoint.as_str(),
            connection_index = slot.global_index,
            "ws_event_audit: a socket's contract list was not recorded; the socket's next \
             subscription change records the whole list again (counted on every drop, \
             logged once per episode)"
        );
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::websocket::pool_budget::DhanAccount;
    use tickvault_common::types::ExchangeSegment;

    fn slot(global_index: u8) -> ConnectionSlot {
        ConnectionSlot {
            account: DhanAccount::Primary,
            endpoint: DhanEndpointType::MainFeed,
            pool_index: global_index,
            global_index,
        }
    }

    fn guard(n: u64) -> SubscribeGuard {
        let set = (0..n)
            .map(|security_id| SubscribeInstrument {
                security_id,
                segment: ExchangeSegment::NseFno,
            })
            .collect();
        SubscribeGuard::try_new(DhanEndpointType::MainFeed, set).expect("under the cap")
    }

    /// The whole set travels, past one subscribe message's 100 instruments,
    /// and a full channel refuses without blocking.
    #[test]
    fn test_send_held_set_carries_the_whole_set_and_never_blocks() {
        let (tx, mut rx) = mpsc::channel(1);
        assert!(send_held_set(&tx, slot(3), &guard(250)));
        assert!(!send_held_set(&tx, slot(3), &guard(1)), "full: refused");
        let event = rx.try_recv().expect("one event");
        assert_eq!((event.connection_index, event.instruments.len()), (3, 250));
        assert_eq!(event.endpoint, DhanEndpointType::MainFeed);
        assert!(send_held_set(&tx, slot(3), &guard(1)), "room again");
    }

    #[test]
    fn test_install_held_set_audit_keeps_the_first_and_publish_held_set_reaches_it() {
        // Roomy: other tests in this binary may drive real sockets meanwhile.
        let (tx, mut rx) = mpsc::channel(65_536);
        assert!(install_held_set_audit(tx));
        let (second, _rx2) = mpsc::channel(1);
        assert!(!install_held_set_audit(second), "the first one stays");
        publish_held_set(slot(29), &guard(2));
        let mut seen = false;
        while let Ok(event) = rx.try_recv() {
            seen |= event.connection_index == 29 && event.instruments.len() == 2;
        }
        assert!(seen, "publish_held_set reached the installed channel");
    }
}
