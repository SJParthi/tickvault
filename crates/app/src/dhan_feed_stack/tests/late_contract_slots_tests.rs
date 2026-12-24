//! Late contracts use every free main-feed slot (2026-12-24).

use super::super::topup_slots::{
    AttachClock, CONTRACTS_NOT_SUBSCRIBED_GAUGE, CONTRACTS_WANTED_GAUGE, LateAttempt,
    LatePlacement, TopUpSlot, contract_file_landed, missing_at_finish,
    place_late_contracts_in_order,
};
use super::*;
use crate::dhan_contract_universe::ContractSelection;

/// One late attempt as the attach runs it, with no unopened connection.
fn offer_late(
    selection: &[SubscribeInstrument],
    sent: &mut std::collections::HashSet<(u64, u8)>,
    pending: &mut Vec<PendingTopUp>,
    spot_topup: &mut Option<TopUpSlot>,
    live: &mut Vec<TopUpSlot>,
) -> LatePlacement {
    let at = LateAttempt {
        attempts: 1,
        budget: 10_000,
        unopened_room: 0,
        loss_word: 0,
    };
    place_late_contracts_in_order(
        selection,
        sent,
        pending,
        live,
        spot_topup.as_mut(),
        &at,
        None,
        |rest, _, _| {
            assert_eq!(rest.len(), 0, "no connection is left to open");
            0
        },
    )
}

fn contracts(n: u64) -> Vec<SubscribeInstrument> {
    (1..=n)
        .map(|id| inst(id, ExchangeSegment::NseFno))
        .collect()
}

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
    let mut sent = std::collections::HashSet::new();
    let mut pending = Vec::new();
    let late = offer_late(
        &contracts(3_322),
        &mut sent,
        &mut pending,
        &mut spot_topup,
        &mut live,
    );
    assert_eq!((late.placed.len(), late.owed), (3_322, 0));
    assert_eq!(pending.len(), 2, "both sockets still have to answer");
    let (on_a, _) = extended_with_ack(rx_a.recv().await.expect("contract socket"));
    let (on_spot, _) = extended_with_ack(spot_rx.recv().await.expect("spot socket"));
    assert_eq!((on_a.len(), on_spot.len()), (141, 3_181));
    assert_eq!(live[0].1, 0);
    assert_eq!(
        backup_socket_room(spot_topup.as_ref(), false, &live),
        Some(555),
        "the backup copies get only what the contracts did not need"
    );
}

/// A connection nobody opened is used before the spot socket, so the spot
/// socket keeps its room for the backup copies.
#[tokio::test]
async fn an_unopened_connection_is_used_before_the_spot_socket() {
    let run = |unopened_room: usize, opens: usize| {
        let (spot, _spot_rx) = topup_slot(3_736);
        let (live_a, _rx_a) = topup_slot(1_000);
        let mut spot = spot;
        let mut live = vec![live_a];
        let mut sent = std::collections::HashSet::new();
        let at = LateAttempt {
            attempts: 1,
            budget: 10_000,
            unopened_room,
            loss_word: 0,
        };
        let late = place_late_contracts_in_order(
            &contracts(6_500),
            &mut sent,
            &mut Vec::new(),
            &mut live,
            Some(&mut spot),
            &at,
            None,
            |rest, sent, _| {
                assert_eq!(rest.len(), 5_500, "the live contract socket goes first");
                sent.extend(rest[..opens].iter().map(contract_identity));
                opens
            },
        );
        (late.placed.len(), late.owed, spot.1)
    };
    assert_eq!(
        run(5_000, 5_000),
        (6_500, 0, 3_236),
        "500 on the spot socket"
    );
    assert_eq!(run(10_000, 5_500), (6_500, 0, 3_736), "spot room untouched");
    // The connection would not open: the spot socket takes what it can, and
    // the rest is owed and offered again.
    assert_eq!(run(5_000, 0), (4_736, 1_764, 0));
}

/// Regression: a socket parked after an 805 still takes one command and acts
/// on it only once it is back. It was offered late contracts first, by its
/// place in the list, while a live socket had room.
#[test]
fn test_regression_a_parked_socket_is_offered_late_contracts_last() {
    let (book, _rounds) = crate::subscribe_reconcile::SubscribeReconcile::new(false);
    // Connection 2 is down. The upper half of the word is a change count,
    // never a socket.
    let loss_word = (7u64 << 32) | (1 << 2);
    let run = |n: u64, loss_word: u64, spot_room: usize| {
        let (mut spot, _spot_rx) = topup_slot(spot_room);
        let (parked, mut parked_rx) = topup_slot(60);
        let (up, mut up_rx) = topup_slot(100);
        for (index, slot) in [(2, &parked), (3, &up)] {
            book.record_subscribed(&slot.0, &[]);
            book.note_socket_index(&slot.0, index);
        }
        let mut live = vec![parked, up];
        let at = LateAttempt {
            attempts: 1,
            budget: 10_000,
            unopened_room: 0,
            loss_word,
        };
        let late = place_late_contracts_in_order(
            &contracts(n),
            &mut std::collections::HashSet::new(),
            &mut Vec::new(),
            &mut live,
            Some(&mut spot),
            &at,
            Some(&book),
            |_, _, _| 0,
        );
        assert_eq!(live.len(), 2, "no socket is lost from the list");
        let got = |rx: &mut tokio::sync::mpsc::Receiver<LiveSubscriptionCommand>| {
            rx.try_recv().map_or(0, |c| extended_with_ack(c).0.len())
        };
        (got(&mut parked_rx), got(&mut up_rx), late.owed)
    };
    assert_eq!(
        run(60, loss_word, 0),
        (0, 60, 0),
        "the live socket has room"
    );
    assert_eq!(
        run(130, loss_word, 0),
        (30, 100, 0),
        "with no other room, a parked socket is better than nothing"
    );
    assert_eq!(run(200, loss_word, 0), (60, 100, 40));
    assert_eq!(run(60, 0, 0), (60, 0, 0), "both up: the list order stands");
    // Both down: the spot socket goes first when it has room, else the list
    // order stands too.
    assert_eq!(run(60, 0b1100, 500), (0, 0, 0));
    assert_eq!(run(60, 0b1100, 0), (60, 0, 0));
}

/// More contracts than newly priced stocks explain is price drift: nothing is
/// sent and nothing is owed.
#[test]
fn a_drifted_selection_is_refused_and_not_owed() {
    let (live_a, _rx) = topup_slot(5_000);
    let mut live = vec![live_a];
    let mut sent = std::collections::HashSet::new();
    let at = LateAttempt {
        attempts: 1,
        budget: 102,
        unopened_room: 5_000,
        loss_word: 0,
    };
    let late = place_late_contracts_in_order(
        &contracts(103),
        &mut sent,
        &mut Vec::new(),
        &mut live,
        None,
        &at,
        None,
        |rest, _, _| {
            assert_eq!(rest.len(), 0, "a refused selection opens nothing");
            0
        },
    );
    assert_eq!((late.placed.len(), late.owed, sent.len()), (0, 0, 0));
    assert_eq!(live[0].1, 5_000);
}

/// The attach itself must go through [`place_late_contracts`] and hand the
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
        "let late = place_late_contracts(",
        "&dialed_spots,",
        "late_settle.keep_waiting(unsettled, late_progress, Instant::now())",
        "if !(chasing || settling) || is_last_attempt(clock.now()) {",
        "&& clock.now() < late_chase_until(attach_started_ist);",
        "let now_ist = clock.now();",
        // A contract file that lands after the 10:00 give-up is dialed
        // (2026-12-24), and that give-up is counted once.
        "&& contract_file_landed(&crate::dhan_universe::today_ist_date())",
        "widen_only = false;",
        "attach_started_ist = now_ist;",
        "if done && contracts_done {",
        "if !contracts_done && !contracts_gave_up {",
        "dialed_spots.entry(underlying.clone()).or_insert(*paise)",
        "let contracts_not_subscribed = record_contracts_not_subscribed(",
        "register_topup_metrics();",
        "dialed_centres::restore(&crate::dhan_universe::today_ist_date())",
        "dialed_centres::save_if_grown(&today_date, &dialed_spots, &mut centres_saved);",
        "report_missing_at_finish(attempts, contracts_not_subscribed, &contracts);",
        "price_wait.note(pending, attempts, &contracts);",
    ] {
        assert!(attach.contains(needle), "the attach lost: {needle}");
    }
}

/// A truncated top-up gives its unused slots back to the socket it went to,
/// matched by channel because the slot order rotates.
#[tokio::test]
async fn test_regression_a_truncated_late_top_up_returns_its_room() {
    let (spot, mut spot_rx) = topup_slot(3_736);
    let (live_a, _rx_a) = topup_slot(0);
    let mut spot_topup = Some(spot);
    let mut live = vec![live_a];
    let selection = contracts(3_181);
    let mut sent = std::collections::HashSet::new();
    let mut pending = Vec::new();
    assert_eq!(
        offer_late(
            &selection,
            &mut sent,
            &mut pending,
            &mut spot_topup,
            &mut live
        )
        .placed
        .len(),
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
        )
        .placed
        .len(),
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
    assert!(!wait.keep_waiting(false, true, t0));
    assert!(wait.keep_waiting(true, true, t0));
    assert!(wait.keep_waiting(true, false, at(10)));
    assert!(wait.keep_waiting(true, false, at(179)));
    assert!(!wait.keep_waiting(true, false, at(180)));
    // Four stocks price on four polls in a row: each new top-up gets the
    // whole wait, however long ago the first one went out.
    for poll in 4..8 {
        assert!(wait.keep_waiting(true, true, at(poll * 60)));
    }
    assert!(!wait.keep_waiting(false, false, at(481)));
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

/// Regression, 2026-12-24: on a Muhurat afternoon or evening the attach was
/// past every one of its times before the session opened, so it finished with
/// no stock option. It must still be looking 15 minutes after the open.
#[test]
fn test_regression_the_attach_follows_a_late_special_session() {
    const fn hm(h: u32, m: u32) -> u32 {
        h * 3_600 + m * 60
    }
    for (what, open, close, box_up) in [
        ("afternoon", hm(14, 5), hm(15, 40), hm(13, 6)),
        ("evening", hm(18, 0), hm(19, 0), hm(17, 5)),
        ("long day", hm(9, 30), hm(23, 0), hm(8, 30)),
    ] {
        let clock = AttachClock::for_day(Some((open, close)), false, box_up);
        assert!(clock.is_special(), "{what}");
        let started = clock.at(box_up);
        assert!(
            !is_last_attempt(started),
            "{what}: the first look is the last"
        );
        assert!(
            clock.at(open - 1) < PREOPEN_READY_DEADLINE_IST_SECS,
            "{what}: waits for prices before the open"
        );
        assert_eq!(clock.at(open), 9 * 3_600, "{what}");
        for wall in [open, open + 720, open + 900] {
            let now = clock.at(wall);
            assert!(now < late_chase_until(started), "{what}: stopped chasing");
            assert!(!is_last_attempt(now), "{what}");
            assert_eq!(
                attach_retry_secs(now, started, 5),
                DEPTH_ATTACH_PREOPEN_RETRY_SECS,
                "{what}"
            );
        }
        assert!(
            clock.at(open + 720) >= PREOPEN_READY_DEADLINE_IST_SECS,
            "{what}: and stops waiting 12 minutes in"
        );
        // The end: one last attempt inside the last poll, then the hard stop.
        assert!(!is_last_attempt(clock.at(close - 61)), "{what}");
        assert!(is_last_attempt(clock.at(close - 60)), "{what}");
        assert!(clock.at(close - 1) < DEPTH_ATTACH_HARD_STOP_IST_SECS);
        assert_eq!(clock.at(close), DEPTH_ATTACH_HARD_STOP_IST_SECS, "{what}");
        assert!(
            (1..86_400).all(|s| clock.at(s - 1) <= clock.at(s)),
            "{what}: the clock never goes backwards"
        );
    }
}

/// Every ordinary day, and a session that opens in the regular morning, keeps
/// the wall clock exactly.
#[test]
fn the_attach_clock_is_the_wall_clock_on_any_other_day() {
    let evening = Some((18 * 3_600, 19 * 3_600));
    let morning = 9 * 3_600;
    for (special, trading, started) in [
        (None, true, morning),
        (None, false, morning),
        // A drill Saturday from 09:15.
        (Some((33_300, 45_000)), false, morning),
        // Times that make no window.
        (Some((60_000, 60_000)), false, morning),
        // A trading day that also has an evening session, before its close.
        (evening, true, morning),
    ] {
        let clock = AttachClock::for_day(special, trading, started);
        assert!(!clock.is_special(), "{special:?}");
        assert!((0..86_400).all(|s| clock.at(s) == s), "{special:?}");
    }
    assert!(AttachClock::for_day(evening, true, DEPTH_ATTACH_HARD_STOP_IST_SECS).is_special());
    // The attach takes today's clock, whatever day and calendar that is.
    assert_eq!(AttachClock::for_attach(), AttachClock::today());
}

/// Regression, 2026-12-24: a contract file that first landed after the 10:00
/// give-up was never read, so the day had no option.
#[test]
fn test_regression_a_contract_file_that_lands_late_is_seen() {
    use crate::dhan_contract_universe::{
        ContractRow, contract_artifact_path, write_contract_artifact,
    };
    // A date no other test uses.
    let date = "1972-05-06";
    assert!(!contract_file_landed(date), "not there yet");
    write_contract_artifact(date, &[]).expect("writes");
    assert!(
        !contract_file_landed(date),
        "an empty list is not an answer"
    );
    let row = ContractRow {
        i: 7,
        x: "NSE".to_owned(),
        c: "OPTSTK".to_owned(),
        e: 19_720_525,
        s: 100_000,
        l: "CE".to_owned(),
        u: "ITC".to_owned(),
        z: 1,
    };
    write_contract_artifact(date, &[row]).expect("writes");
    let landed = contract_file_landed(date);
    std::fs::remove_file(contract_artifact_path(date)).expect("cleanup");
    assert!(landed);
}

/// Regression, 2026-12-24: the quick check stopped at exactly 09:15:00, so a
/// stock that got its first price at the open waited a minute for its options.
#[test]
fn attach_retry_secs_stays_quick_until_every_stock_has_a_price() {
    const NINE: u32 = 9 * 3_600;
    const QUICK: u64 = DEPTH_ATTACH_PREOPEN_RETRY_SECS;
    const SLOW: u64 = DEPTH_ATTACH_RETRY_SECS;
    let morning = NINE - 1_800;
    let midday = 11 * 3_600;
    for (now, started, unpriced, want, why) in [
        (
            NINE - 1,
            morning,
            200,
            SLOW,
            "no price can exist before 09:00",
        ),
        (NINE, morning, 200, QUICK, "pre-open, as before"),
        (NINE + 600, morning, 0, QUICK, "pre-open, as before"),
        (
            NINE + 900,
            morning,
            28,
            QUICK,
            "09:15:00, 28 stocks unpriced",
        ),
        (NINE + 900, morning, 0, SLOW, "09:15:00, every stock priced"),
        (
            NINE + 1_799,
            morning,
            1,
            QUICK,
            "09:29:59, one still unpriced",
        ),
        (NINE + 1_800, morning, 1, SLOW, "09:30, the chase is over"),
        (
            midday + 899,
            midday,
            40,
            QUICK,
            "just after a midday restart",
        ),
        (midday + 900, midday, 40, SLOW, "15 minutes after it"),
    ] {
        assert_eq!(attach_retry_secs(now, started, unpriced), want, "{why}");
    }
}

/// The normal morning wait is two lines, not one per attempt.
#[test]
fn the_price_wait_is_noted_only_when_it_starts_and_ends() {
    let none = ContractSelection::default();
    let mut wait = PriceWait::default();
    let noted: Vec<bool> = [false, true, true, true, false, false]
        .into_iter()
        .zip(1..)
        .map(|(pending, attempt)| wait.note(pending, attempt, &none))
        .collect();
    assert_eq!(noted, [false, true, false, false, true, false]);
}

/// Regression, 2026-12-24: a stock that never got a price is in no list of
/// contracts, so a finish without it read as nothing missing.
#[test]
fn the_finish_names_stocks_that_never_got_a_price() {
    let mut selection = ContractSelection::default();
    assert_eq!(missing_at_finish(0, &selection), None);
    assert_eq!(missing_at_finish(3, &selection), Some(String::new()));
    selection.stocks_without_spot = vec!["ABB".to_owned(), "TITAN".to_owned()];
    assert_eq!(
        missing_at_finish(0, &selection).as_deref(),
        Some("ABB,TITAN")
    );
    selection.stocks_without_spot = (0..60).map(|n| format!("S{n:02}")).collect();
    let named = missing_at_finish(0, &selection).expect("missing");
    assert_eq!(named.split(',').count(), 20, "the first names only");
}

/// An app started after the close finishes on its first attempt instead of
/// sleeping into the hard stop and logging a false error.
#[test]
fn the_attempt_before_the_hard_stop_is_the_last() {
    let stop = DEPTH_ATTACH_HARD_STOP_IST_SECS;
    let poll = u32::try_from(preopen_retry_secs(stop)).expect("fits");
    assert!(is_last_attempt(stop + 1_800));
    assert!(is_last_attempt(stop - poll));
    assert!(!is_last_attempt(stop - poll - 1));
    assert!(!is_last_attempt(CONTRACT_TOPUP_CUTOFF_IST_SECS));
}

/// What `/metrics` shows after `f`.
fn rendered(f: impl FnOnce()) -> String {
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    metrics::with_local_recorder(&recorder, f);
    handle.render()
}

/// Regression, 2026-12-24: both late top-up refusals only logged. Each now
/// counts under its own reason, and both reasons read 0 before the first one.
#[test]
fn test_regression_late_topup_refusals_are_counted_by_reason() {
    let refused = |drift: u64, no_slot: u64, out: &str| {
        for (reason, n) in [("price_drift", drift), ("no_slot", no_slot)] {
            let line = format!("{TOPUP_REFUSED_COUNTER}{{reason=\"{reason}\"}} {n}");
            assert!(
                out.lines().any(|l| l == line),
                "missing `{line}` in:\n{out}"
            );
        }
    };
    // `room` slots free on the one live socket, `budget` contracts explained.
    let offer = |n: u64, room: usize, budget: usize| {
        rendered(|| {
            register_topup_metrics();
            let (slot, _rx) = topup_slot(room);
            top_up_late_contracts_acked(
                &contracts(n),
                &mut std::collections::HashSet::new(),
                &mut [slot],
                &mut Vec::new(),
                1,
                budget,
                0,
                None,
            );
        })
    };
    refused(0, 0, &rendered(register_topup_metrics));
    refused(0, 0, &offer(3, 3, 3));
    refused(1, 0, &offer(4, 4, 3));
    refused(0, 1, &offer(3, 2, 3));
}

/// The gauge counts what was never sent and what no socket ever confirmed,
/// and an empty selection never reads as "nothing missing".
#[test]
fn the_unsubscribed_gauge_counts_unsent_and_unanswered_contracts() {
    let selection = contracts(10);
    let (slot, _rx) = topup_slot(2);
    let mut slots = [slot];
    let mut sent: std::collections::HashSet<(u64, u8)> =
        selection[..5].iter().map(contract_identity).collect();
    let mut pending: Vec<PendingTopUp> = Vec::new();
    let check = |selection: &[SubscribeInstrument],
                 sent: &std::collections::HashSet<(u64, u8)>,
                 pending: &[PendingTopUp],
                 owed: usize,
                 want: usize| {
        let mut got = usize::MAX;
        let out = rendered(|| {
            got = record_contracts_not_subscribed(selection, sent, pending, owed);
        });
        assert_eq!(got, want);
        let line = format!("{CONTRACTS_NOT_SUBSCRIBED_GAUGE} {want}");
        assert!(
            out.lines().any(|l| l == line),
            "missing `{line}` in:\n{out}"
        );
        // 2026-12-24: the finish repeats the headroom check on what is held.
        let held = crate::dhan_live_universe::LIVE_UNIVERSE_TOTAL_GAUGE;
        assert!(out.lines().any(|l| l.starts_with(&format!("{held} "))));
        // Ten were chosen, whatever happened to them since.
        let wanted = format!("{CONTRACTS_WANTED_GAUGE} 10");
        assert!(out.lines().any(|l| l == wanted), "{out}");
    };
    check(&selection, &sent, &pending, 5, 5);
    // Two more are queued on a socket that never answers: still not known to
    // be subscribed, beside the three no socket was offered.
    top_up_late_contracts_acked(
        &selection,
        &mut sent,
        &mut slots,
        &mut pending,
        1,
        10,
        0,
        None,
    );
    assert_eq!((sent.len(), pending.len()), (7, 1));
    check(&selection, &sent, &pending, 3, 5);
    check(&[], &sent, &pending, 3, 5);
    // The socket answered and holds them; the last three were sent as well.
    pending.clear();
    sent.extend(selection.iter().map(contract_identity));
    check(&selection, &sent, &pending, 0, 0);
}
