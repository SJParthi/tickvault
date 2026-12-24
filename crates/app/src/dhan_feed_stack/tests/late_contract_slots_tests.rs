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
        "open_sockets_for_late_contracts(",
        "late_settle.keep_waiting(unsettled, Instant::now())",
        "if !chasing && !settling {",
        "dialed_spots.entry(underlying.clone()).or_insert(*paise)",
    ] {
        assert!(attach.contains(needle), "the attach lost: {needle}");
    }
}

/// One late top-up attempt exactly as the attach runs it.
fn offer_late(
    selection: &[SubscribeInstrument],
    sent: &mut std::collections::HashSet<(u64, u8)>,
    pending: &mut Vec<PendingTopUp>,
    spot_topup: &mut Option<(tokio::sync::mpsc::Sender<LiveSubscriptionCommand>, usize)>,
    live: &mut [(tokio::sync::mpsc::Sender<LiveSubscriptionCommand>, usize)],
) -> usize {
    let (mut slots, spot_offered) = late_contract_slots(spot_topup.as_ref(), false, live);
    let placed =
        top_up_late_contracts_acked(selection, sent, &mut slots, pending, 1, 10_000, 0, None);
    write_back_late_contract_rooms(slots, spot_offered, spot_topup, live);
    placed
}

/// A truncated top-up gives its unused slots back to the socket it went to,
/// matched by channel because the slot order rotates.
#[tokio::test]
async fn test_regression_a_truncated_late_top_up_returns_its_room() {
    let (spot, mut spot_rx) = topup_slot(3_736);
    let (live_a, _rx_a) = topup_slot(0);
    let mut spot_topup = Some(spot);
    let mut live = vec![live_a];
    let selection: Vec<SubscribeInstrument> = (1..=3_181)
        .map(|id| inst(id, ExchangeSegment::NseFno))
        .collect();
    let mut sent = std::collections::HashSet::new();
    let mut pending = Vec::new();
    assert_eq!(
        offer_late(
            &selection,
            &mut sent,
            &mut pending,
            &mut spot_topup,
            &mut live
        ),
        3_181
    );
    assert_eq!(spot_topup.as_ref().map(|(_, r)| *r), Some(555));
    let (more, ack) = extended_with_ack(spot_rx.try_recv().expect("queued"));
    ack.send(ExtendOutcome::Truncated {
        not_held: more[1_000..].to_vec(),
    })
    .expect("the attach is waiting");

    let mut rooms = Vec::new();
    assert_eq!(
        reconcile_pending_topups(&mut pending, &mut sent, &mut rooms, 2),
        2_181
    );
    return_rooms(rooms, &mut spot_topup, false, &mut live);
    assert_eq!(
        spot_topup.as_ref().map(|(_, r)| *r),
        Some(2_736),
        "5,000 less what the socket really holds"
    );
    assert_eq!(live[0].1, 0, "another socket's room is untouched");
    assert_eq!(
        offer_late(
            &selection,
            &mut sent,
            &mut pending,
            &mut spot_topup,
            &mut live
        ),
        2_181,
        "every contract the socket did not take is offered again"
    );
}

/// A spot socket the overflow filled exactly has no live entry; its returned
/// room makes one, and an unknown channel's room goes nowhere.
#[test]
fn returned_room_finds_its_socket_or_is_dropped() {
    let (spot, _rx) = topup_slot(0);
    let (stranger, _rx2) = topup_slot(9);
    let (tx, _) = spot.clone();
    let mut spot_topup = Some(spot);
    let mut live = Vec::new();
    return_rooms(
        vec![(tx.clone(), 7), stranger],
        &mut spot_topup,
        true,
        &mut live,
    );
    assert_eq!(live.len(), 1);
    assert!(live[0].0.same_channel(&tx));
    assert_eq!(live[0].1, 7);
    return_rooms(vec![(tx, 3)], &mut spot_topup, true, &mut live);
    assert_eq!(live[0].1, 10);
    assert_eq!(spot_topup.map(|(_, r)| r), Some(0));
}

/// The attach waits for the sockets' answers, but never for ever.
#[test]
fn the_settle_wait_is_bounded_and_starts_over() {
    let t0 = Instant::now();
    let at = |secs| t0 + std::time::Duration::from_secs(secs);
    let mut wait = SettleWait::default();
    assert!(!wait.keep_waiting(false, t0));
    assert!(wait.keep_waiting(true, t0));
    assert!(wait.keep_waiting(true, at(179)));
    assert!(!wait.keep_waiting(true, at(180)));
    assert!(!wait.keep_waiting(false, at(181)));
    assert!(wait.keep_waiting(true, at(200)), "a new wait starts fresh");
}

/// A normal morning keeps the 09:30 cutoff; a midday restart still gets
/// fifteen minutes for prices to arrive.
#[test]
fn late_prices_are_chased_after_a_midday_restart_too() {
    assert_eq!(
        late_chase_until(8 * 3_600 + 1_800),
        CONTRACT_TOPUP_CUTOFF_IST_SECS
    );
    assert_eq!(late_chase_until(12 * 3_600), 12 * 3_600 + 900);
}
