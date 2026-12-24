//! Late contracts use every free main-feed slot (2026-12-24).

use super::*;

/// Regression, live 2026-12-24: the first dial fitted the four contract
/// sockets, so the spot socket was never offered, and 3,181 late contracts
/// were refused with 3,736 slots free on it. The contract sockets are used
/// first, the spot socket last, and every room goes back to its owner.
#[tokio::test]
async fn test_regression_late_contracts_use_the_spot_sockets_free_slots_last() {
    let (spot, mut spot_rx) = topup_slot(3_736);
    let (live_a, mut rx_a) = topup_slot(141);
    let mut spot_topup = Some(spot);
    let mut live = vec![live_a];
    let selection: Vec<SubscribeInstrument> = (1..=3_322)
        .map(|id| inst(id, ExchangeSegment::NseFno))
        .collect();
    let mut sent = std::collections::HashSet::new();

    let (mut slots, spot_offered) = late_contract_slots(spot_topup.as_ref(), false, &live);
    assert!(spot_offered);
    let placed = top_up_late_contracts(&selection, &mut sent, &mut slots, 1, 10_000);
    write_back_late_contract_rooms(slots, spot_offered, &mut spot_topup, &mut live);

    assert_eq!(placed, 3_322, "nothing is refused while a slot is free");
    assert_eq!(
        extended(rx_a.recv().await.expect("contract socket")).len(),
        141
    );
    assert_eq!(
        extended(spot_rx.recv().await.expect("spot socket")).len(),
        3_181
    );
    assert_eq!(live.iter().map(|(_, r)| *r).collect::<Vec<_>>(), vec![0]);
    assert_eq!(
        backup_socket_room(spot_topup.as_ref(), false, &live),
        Some(555),
        "the backup copies get only what the contracts did not need"
    );
    // Once the overflow used the spot socket its room is already in
    // `live_topups`, and it is not offered twice.
    let (slots, spot_offered) = late_contract_slots(spot_topup.as_ref(), true, &live);
    assert!(!spot_offered);
    assert_eq!(slots.len(), live.len());
}

/// The attach itself must go through [`late_contract_slots`] and hand the
/// dialed prices back to the selection. The test module is cut out first,
/// so the needles cannot match themselves.
#[test]
fn the_late_top_up_offers_the_spot_socket_and_freezes_dialed_prices() {
    let full = include_str!("../../dhan_feed_stack.rs");
    let src = full
        .split(concat!("#[cfg(", "test)]"))
        .next()
        .unwrap_or(full);
    let attach = src
        .split(concat!("async fn attach_depth_", "when_available("))
        .nth(1)
        .expect("the attach");
    for needle in [
        "late_contract_slots(spot_topup.as_ref(), spot_topup_used, &live_topups)",
        "write_back_late_contract_rooms(",
        "&dialed_spots,",
        "dialed_spots.entry(underlying.clone()).or_insert(*paise)",
    ] {
        assert!(attach.contains(needle), "the attach lost: {needle}");
    }
}
