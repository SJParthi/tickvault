//! Which live sockets a widen or a late contract top-up may extend, and how
//! each socket gets its unused room back. O(sockets) per attempt, cold.

use tickvault_core::websocket::pool_supervisor::LiveSubscriptionCommand;
use tokio::sync::mpsc::Sender;

/// The live connections a widen may extend, spot connection first.
///
/// The boot spot connection's room is offered only while the contract overflow
/// has not claimed it (`spot_topup_used`); once it has, whatever it left is
/// already in `live_topups`, and offering it twice would double-count the room.
/// Returns the slots and whether slot 0 is the spot connection, so
/// [`write_back_widen_rooms`] can return each room to its owner.
pub(super) fn widen_slots(
    spot_topup: Option<&(Sender<LiveSubscriptionCommand>, usize)>,
    spot_topup_used: bool,
    live_topups: &[(Sender<LiveSubscriptionCommand>, usize)],
) -> (Vec<(Sender<LiveSubscriptionCommand>, usize)>, bool) {
    let mut slots = Vec::with_capacity(live_topups.len().saturating_add(1));
    let spot_first = match spot_topup {
        Some((tx, spare)) if !spot_topup_used => {
            slots.push((tx.clone(), *spare));
            true
        }
        _ => false,
    };
    slots.extend(live_topups.iter().cloned());
    (slots, spot_first)
}

/// Return each slot's remaining room to where it came from, after
/// [`send_extend_chunks`] spent some of it.
pub(super) fn write_back_widen_rooms(
    slots: Vec<(Sender<LiveSubscriptionCommand>, usize)>,
    spot_first: bool,
    spot_topup: &mut Option<(Sender<LiveSubscriptionCommand>, usize)>,
    live_topups: &mut [(Sender<LiveSubscriptionCommand>, usize)],
) {
    let mut rooms = slots.into_iter().map(|(_, room)| room);
    if spot_first && let (Some(room), Some((_, spare))) = (rooms.next(), spot_topup.as_mut()) {
        *spare = room;
    }
    for (room, (_, live_room)) in rooms.zip(live_topups.iter_mut()) {
        *live_room = room;
    }
}

/// The live connections a late contract top-up may extend: the contract
/// sockets first, the spot socket LAST, so the spot socket's room stays free
/// for the backup copies whenever the contract sockets can carry the rest
/// (scope lock 2026-10-02: backups take only slots contracts do not need).
/// Same one-owner rule as [`widen_slots`]: once the overflow used the spot
/// socket, its remainder is already in `live_topups` and is not offered twice.
pub(super) fn late_contract_slots(
    spot_topup: Option<&(Sender<LiveSubscriptionCommand>, usize)>,
    spot_topup_used: bool,
    live_topups: &[(Sender<LiveSubscriptionCommand>, usize)],
) -> (Vec<(Sender<LiveSubscriptionCommand>, usize)>, bool) {
    let (mut slots, spot_first) = widen_slots(spot_topup, spot_topup_used, live_topups);
    if spot_first {
        slots.rotate_left(1);
    }
    (slots, spot_first)
}

/// Undo [`late_contract_slots`]' order and return each room to its owner.
pub(super) fn write_back_late_contract_rooms(
    mut slots: Vec<(Sender<LiveSubscriptionCommand>, usize)>,
    spot_offered: bool,
    spot_topup: &mut Option<(Sender<LiveSubscriptionCommand>, usize)>,
    live_topups: &mut [(Sender<LiveSubscriptionCommand>, usize)],
) {
    if spot_offered {
        slots.rotate_right(1);
    }
    write_back_widen_rooms(slots, spot_offered, spot_topup, live_topups);
}
