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
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use tickvault_common::error_code::ErrorCode;
use tickvault_common::types::ExchangeSegment;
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

/// Bitmask of open `MainFeed` contract sockets (`pool_index > 0`, bit
/// `1 << slot.global_index`) whose confirmed `SubscribeGuard` currently carries
/// at least one `ExchangeSegment::McxComm` instrument.
///
/// Updated on every confirmed subscribe / in-place `Extend` / `Resubscribe`
/// ([`publish_held_set`]) and cleared on every disconnect / park / fresh dial /
/// task exit ([`clear_held_set`] + [`LiveMcxSocketGuard`]). Wait-free O(1)
/// query so `feed_time_page` only opens its MCX `no_candles` window once a
/// contract socket is actually open with a commodity on the wire.
static LIVE_MCX_CONTRACT_SOCKETS_MASK: AtomicU64 = AtomicU64::new(0);

#[inline]
const fn mcx_contract_socket_bit(slot: ConnectionSlot) -> Option<u64> {
    if matches!(slot.endpoint, DhanEndpointType::MainFeed)
        && slot.pool_index > 0
        && slot.global_index < 64
    {
        Some(1u64 << slot.global_index)
    } else {
        None
    }
}

/// True iff at least one open `MainFeed` contract socket (`pool_index > 0`)
/// currently holds a confirmed `ExchangeSegment::McxComm` subscription.
///
/// Wait-free O(1) atomic load, zero allocation, zero lock.
#[inline]
#[must_use]
pub fn any_live_mcx_contract_socket() -> bool {
    LIVE_MCX_CONTRACT_SOCKETS_MASK.load(Ordering::Acquire) != 0
}

/// Installs the process's held-set channel. `false` when one is already
/// installed (the first one stays).
pub fn install_held_set_audit(tx: mpsc::Sender<HeldSetEvent>) -> bool {
    metrics::counter!(HELD_SET_AUDIT_DROPPED_METRIC).increment(0);
    HELD_SET_TX.set(tx).is_ok()
}

/// Hands `slot`'s current set to the installed channel, if any, and updates
/// the wait-free live MCX contract-socket bitmask. O(held), once per confirmed
/// change; never blocks and never awaits.
pub(crate) fn publish_held_set(slot: ConnectionSlot, guard: &SubscribeGuard) {
    if let Some(bit) = mcx_contract_socket_bit(slot) {
        if guard.has_segment(ExchangeSegment::McxComm) {
            LIVE_MCX_CONTRACT_SOCKETS_MASK.fetch_or(bit, Ordering::Release);
        } else {
            LIVE_MCX_CONTRACT_SOCKETS_MASK.fetch_and(!bit, Ordering::Release);
        }
    }
    if let Some(tx) = HELD_SET_TX.get() {
        let _delivered = send_held_set(tx, slot, guard);
    }
}

/// Shared test-only lock serializing tests in `tickvault-core` that observe or
/// mutate the process-wide `LIVE_MCX_CONTRACT_SOCKETS_MASK`.
#[cfg(test)]
pub(crate) static LIVE_MCX_MASK_TEST_LOCK: tokio::sync::Mutex<()> =
    tokio::sync::Mutex::const_new(());

/// Clears `slot` from the live MCX contract-socket register when a socket
/// disconnects, backs off, parks, or begins a fresh dial. O(1), wait-free.
// TEST-EXEMPT: covered by test_any_live_mcx_contract_socket_tracks_open_mcx_sockets_and_ignores_non_contract_slots
pub(crate) fn clear_held_set(slot: ConnectionSlot) {
    if let Some(bit) = mcx_contract_socket_bit(slot) {
        LIVE_MCX_CONTRACT_SOCKETS_MASK.fetch_and(!bit, Ordering::Release);
    }
}

/// RAII drop guard ensuring a connection task's live MCX bit is always cleared
/// on return, cancellation, or unwind. O(1).
pub(crate) struct LiveMcxSocketGuard(ConnectionSlot);

impl LiveMcxSocketGuard {
    #[inline]
    pub(crate) const fn new(slot: ConnectionSlot) -> Self {
        Self(slot)
    }
}

impl Drop for LiveMcxSocketGuard {
    fn drop(&mut self) {
        clear_held_set(self.0);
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

    fn slot_of(endpoint: DhanEndpointType, pool_index: u8, global_index: u8) -> ConnectionSlot {
        ConnectionSlot {
            account: DhanAccount::Primary,
            endpoint,
            pool_index,
            global_index,
        }
    }

    fn guard_with(endpoint: DhanEndpointType, items: &[(u64, ExchangeSegment)]) -> SubscribeGuard {
        let set = items
            .iter()
            .map(|&(security_id, segment)| SubscribeInstrument {
                security_id,
                segment,
            })
            .collect();
        SubscribeGuard::try_new(endpoint, set).expect("under the cap")
    }

    #[test]
    fn test_any_live_mcx_contract_socket_tracks_open_mcx_sockets_and_ignores_non_contract_slots() {
        let _lock = LIVE_MCX_MASK_TEST_LOCK.blocking_lock();
        LIVE_MCX_CONTRACT_SOCKETS_MASK.store(0, Ordering::SeqCst);

        assert!(!any_live_mcx_contract_socket(), "empty before any dial");

        // Socket 0 (spots), Depth20, and out-of-range global_index >= 64 never count.
        let spot_slot = slot_of(DhanEndpointType::MainFeed, 0, 0);
        let depth_slot = slot_of(DhanEndpointType::Depth20, 1, 5);
        let huge_slot = slot_of(DhanEndpointType::MainFeed, 1, 64);
        let mcx_guard = guard_with(
            DhanEndpointType::MainFeed,
            &[(51_001, ExchangeSegment::McxComm)],
        );
        let depth_mcx = guard_with(
            DhanEndpointType::Depth20,
            &[(51_001, ExchangeSegment::McxComm)],
        );
        publish_held_set(spot_slot, &mcx_guard);
        publish_held_set(depth_slot, &depth_mcx);
        publish_held_set(huge_slot, &mcx_guard);
        assert!(!any_live_mcx_contract_socket());

        // Contract socket 1 with NSE-only contracts (28 Dec 16:00 morning list): still false.
        let c1 = slot_of(DhanEndpointType::MainFeed, 1, 1);
        let c2 = slot_of(DhanEndpointType::MainFeed, 2, 2);
        let nse_only = guard_with(
            DhanEndpointType::MainFeed,
            &[(100, ExchangeSegment::NseFno)],
        );
        publish_held_set(c1, &nse_only);
        assert!(!any_live_mcx_contract_socket());

        // Contract socket 1 admits MCX_COMM (confirmed subscribe / Extend): flips true!
        publish_held_set(c1, &mcx_guard);
        assert!(any_live_mcx_contract_socket());

        // Second contract socket 2 also holds MCX_COMM; disconnecting c1 keeps mask live.
        publish_held_set(c2, &mcx_guard);
        clear_held_set(c1);
        assert!(any_live_mcx_contract_socket());

        // In-place Resubscribe replacing c2's set with NSE-only clears c2's bit -> false.
        publish_held_set(c2, &nse_only);
        assert!(!any_live_mcx_contract_socket());

        // RAII drop guard clears bit even if caller never calls clear_held_set directly.
        {
            let _drop_guard = LiveMcxSocketGuard::new(c1);
            publish_held_set(c1, &mcx_guard);
            assert!(any_live_mcx_contract_socket());
        }
        assert!(!any_live_mcx_contract_socket());
        clear_held_set(spot_slot);
    }
}
