//! Tests for "no new paper trade in an option whose price is not updating"
//! (owner, 2026-12-24). Times are milliseconds after 09:15:00; every order is
//! decided on the 09:16 candle at 09:17:01.

use super::*;
use proptest::prelude::*;

const OPTION: u64 = 52_175;
const LIMITS: Option<UpdateLimits> = Some(UpdateLimits {
    max_quiet_secs: 5,
    steady_secs: 10,
});
/// The decision: one second after the 09:16 candle ended.
const DECIDE_MS: i64 = 121_000;

fn at_ns(ms: i64) -> i64 {
    OPEN * NS + ms * 1_000_000
}

fn contract(exchange_segment: u8) -> InstrumentKey {
    InstrumentKey {
        security_id: OPTION,
        exchange_segment,
    }
}

/// A chain that listens to the share and to [`OPTION`] in `segment`.
fn chain_with(limits: Option<UpdateLimits>, segment: u8) -> LiveFillChain<Recorder> {
    let mut s = setup(true);
    s.universe.push(contract(segment));
    s.contracts.insert(
        contract(segment),
        ContractSpec {
            tick_paise: 5,
            lot_size: 1,
            symbol: "OPT".to_owned(),
        },
    );
    let p = ChainParams {
        option_updates: limits,
        ..params()
    };
    LiveFillChain::new(Recorder::default(), s, p, (OPEN - 600) * NS).expect("chain")
}

/// The share's trade, or a repeat quote of the option, received at `ms`.
fn packet(ms: i64, option: bool) -> TapTick {
    let secs = ms / 1_000;
    let cum = u32::try_from(secs + 1).expect("fits") * 1_000;
    let mut t = tap(OPEN + secs, at_ns(ms), 100.0, cum, 0);
    t.volume_delta = 1_000;
    t.first_bucket_volume_delta = 1_000;
    if option {
        t.security_id = OPTION;
        t.segment = 2;
        t.new_trade = false;
    }
    t
}

/// The clock from `from` to `to`: the share trades once a second, the option
/// sends a packet at each of `arrivals`, a pass runs every 500 ms and at `to`.
fn run(c: &mut LiveFillChain<Recorder>, (from, to): (i64, i64), arrivals: &[i64]) {
    let share = (from / 1_000..=to / 1_000).map(|s| (s * 1_000 + 300, false));
    let mut packets: Vec<(i64, bool)> = arrivals
        .iter()
        .map(|a| (*a, true))
        .chain(share)
        .filter(|p| (from..=to).contains(&p.0))
        .collect();
    packets.sort_unstable();
    let mut packets = packets.into_iter().peekable();
    let mut now = from;
    loop {
        while let Some((ms, option)) = packets.next_if(|p| p.0 <= now) {
            c.on_tap(&packet(ms, option));
        }
        pass(c, at_ns(now));
        if now >= to {
            return;
        }
        now = (now + 500).min(to);
    }
}

/// Decides one order on the contract's 09:16 candle: orders held after it,
/// and every row it wrote.
fn decide(
    c: &mut LiveFillChain<Recorder>,
    segment: u8,
    kind: IntentKind,
    side: Side,
) -> (usize, Vec<(LiveOrderEventKind, i32, Option<String>)>) {
    // As if it had been listened to from the open.
    c.first_seen_secs.iter_mut().for_each(|v| *v = i64::MIN);
    let mut i = intent(contract(segment), side);
    i.kind = kind;
    let end = OPEN + 120;
    c.decide(
        &i,
        &ClosedBar {
            key: contract(segment),
            frame_index: 1,
            frame_secs: 60,
            bucket_open_secs: end - 60,
            bucket_end_secs: end,
            open: 100.0,
            high: 101.0,
            low: 99.0,
            close: 100.0,
            volume: 1_000,
            tick_count: 60,
            last_tick_exchange_secs: end - 1,
            last_tick_receipt_ns: (end - 1) * NS + 300_000_000,
            close_by: CloseBy::Clock,
            trigger_ns: (end + 1) * NS,
            close_delay_ns: NS,
        },
    );
    let mut out = Vec::new();
    c.drain_outputs(|o| out.push(o));
    (c.held_orders(), events(&out))
}

/// Tells the chain that the paper book holds `shares` of the option.
fn hold(c: &mut LiveFillChain<Recorder>, shares: i64) {
    c.on_position_report(&PositionReport {
        signal_id: None,
        security_id: OPTION,
        segment: 2,
        expected_shares: 0,
        runtime_net_shares: shares,
        runtime_before_shares: None,
        booked_avg_paise: None,
    });
}

/// `None` when the entry was held, else its refusal reason.
fn entry_after(arrivals: &[i64]) -> Option<String> {
    let mut c = chain_with(LIMITS, 2);
    run(&mut c, (0, DECIDE_MS), arrivals);
    let (held, rows) = decide(&mut c, 2, IntentKind::Entry, Side::Buy);
    let reject = rows
        .into_iter()
        .find(|r| r.0 == LiveOrderEventKind::Reject)
        .and_then(|r| r.2);
    assert_eq!(held == 1, reject.is_none(), "held or refused, never both");
    reject
}

fn every(step: i64, from: i64, to: i64) -> Vec<i64> {
    (0..)
        .map(|n| from + n * step)
        .take_while(|t| *t <= to)
        .collect()
}

#[test]
fn test_an_entry_goes_out_only_while_the_option_is_updating() {
    assert_eq!(entry_after(&every(500, 0, DECIDE_MS)), None);
    // Silent since its last burst.
    assert_eq!(
        entry_after(&[0, 45_000, 90_000, 91_000]).as_deref(),
        Some("option_price_not_updating;quiet_ms=30000;steady_ms=31000")
    );
    // Regression: one fresh packet of a slow option is not enough.
    assert_eq!(
        entry_after(&[0, 45_000, 90_000, 118_500]).as_deref(),
        Some("option_price_not_updating;quiet_ms=2500;steady_ms=2500")
    );
    assert_eq!(
        entry_after(&[]).as_deref(),
        Some("option_price_not_updating;no_packet_yet")
    );
}

#[test]
fn test_the_two_limits_hold_to_the_millisecond() {
    // The newest packet, 5 s old and one millisecond more.
    assert_eq!(entry_after(&every(1_000, 0, 116_000)), None);
    assert!(entry_after(&every(1_000, -1, 115_999)).is_some());
    // Ten seconds of packets after a silence, and one millisecond less.
    assert_eq!(entry_after(&every(1_000, 111_000, DECIDE_MS)), None);
    assert!(entry_after(&every(1_000, 111_001, DECIDE_MS)).is_some());
    // Gaps of exactly 5 s are allowed, one of a millisecond more is not.
    assert_eq!(entry_after(&every(5_000, 1_000, DECIDE_MS)), None);
    assert!(entry_after(&[106_000, 111_000, 116_001, 120_000]).is_some());
}

/// Both sides of a new position, on both option exchanges; never a share or
/// an index.
#[test]
fn test_only_options_are_judged_whichever_side_opens_them() {
    for side in [Side::Buy, Side::Sell] {
        for (segment, held) in [(2, 0), (8, 0), (0, 1), (1, 1), (4, 1)] {
            let mut c = chain_with(LIMITS, segment);
            run(&mut c, (0, DECIDE_MS), &[]);
            let got = decide(&mut c, segment, IntentKind::Entry, side);
            assert_eq!(got.0, held, "segment {segment} {side:?}: {:?}", got.1);
        }
    }
}

/// A repeat quote, an older trade, a new trade and a packet with no book all
/// show that the option is updating.
#[test]
fn test_every_kind_of_packet_counts() {
    let kinds: [fn(&mut TapTick); 4] = [
        |_| {},
        |t| t.older_trade = true,
        |t| t.new_trade = true,
        |t| (t.best_bid, t.best_ask) = (0.0, 0.0),
    ];
    for (n, kind) in kinds.into_iter().enumerate() {
        let mut c = chain_with(LIMITS, 2);
        for ms in every(1_000, 100_300, 120_300) {
            c.on_tap(&packet(ms, false));
            let mut t = packet(ms, true);
            kind(&mut t);
            c.on_tap(&t);
            pass(&mut c, at_ns(ms + 100));
        }
        let entry = intent(contract(2), Side::Buy);
        assert_eq!(c.option_entry_refusal(&entry, 1), None, "kind {n}");
    }
}

/// Queued packets do not make an option look silent: the age is counted on
/// the feed this thread has read, not on the wall clock.
#[test]
fn test_a_thread_that_is_behind_does_not_read_as_a_silent_option() {
    let mut c = chain_with(LIMITS, 2);
    run(&mut c, (0, DECIDE_MS), &every(500, 0, DECIDE_MS));
    let entry = intent(contract(2), Side::Buy);
    let wall = at_ns(DECIDE_MS + 9_000);
    c.on_pass_bounded(wall, wall - DAY * NS, true)
        .expect("pass");
    assert_eq!(c.option_entry_refusal(&entry, 1), None);
    // Caught up and still nothing new: now it is silent.
    pass(&mut c, wall);
    assert!(c.option_entry_refusal(&entry, 1).is_some());
}

/// A restart and a new day both begin with nothing known, which refuses.
#[test]
fn test_a_new_day_or_a_restart_waits_for_ten_seconds_of_packets() {
    let mut c = chain_with(LIMITS, 2);
    run(&mut c, (0, DECIDE_MS), &every(500, 0, DECIDE_MS));
    let mut order = intent(contract(2), Side::Buy);
    assert_eq!(c.option_entry_refusal(&order, 1), None);
    c.new_day(at_ns(DECIDE_MS)).expect("new day");
    assert_eq!(
        c.option_entry_refusal(&order, 1).as_deref(),
        Some("option_price_not_updating;no_packet_yet")
    );
    order.kind = IntentKind::Exit;
    assert_eq!(c.option_entry_refusal(&order, 1), None);
}

/// The clock set back or forward, two sockets slightly out of order, and an
/// instrument outside the list.
#[test]
fn test_note_and_refusal_through_clock_steps_and_out_of_order_packets() {
    let mut u = OptionUpdates::new(LIMITS, 1);
    let ok = |u: &OptionUpdates, ms: i64| u.refusal(0, 2, at_ns(ms)).is_none();
    for ms in every(1_000, 0, 20_000) {
        u.note(0, at_ns(ms));
    }
    // The other socket's copy, 300 ms older: nothing changes.
    u.note(0, at_ns(19_700));
    assert!(ok(&u, 25_000), "the newest packet is still the 20 s one");
    // This process's clock is set back: a packet from the future proves
    // nothing past a second.
    assert!(ok(&u, 19_000));
    assert!(!ok(&u, 18_999));
    // The stamps step back, or forward past the limit: a new run.
    for step in [-30_000, 30_000] {
        let mut v = OptionUpdates::new(LIMITS, 1);
        for ms in every(1_000, 0, 20_000) {
            v.note(0, at_ns(ms));
        }
        v.note(0, at_ns(20_000 + step));
        assert!(!ok(&v, 20_000 + step), "step {step}");
        for ms in every(1_000, 21_000 + step, 30_000 + step) {
            v.note(0, at_ns(ms));
        }
        assert!(ok(&v, 30_000 + step), "ten seconds later, step {step}");
    }
    assert!(u.refusal(7, 2, at_ns(20_000)).is_some());
    u.clear();
    assert!(!ok(&u, 20_000));
    let mut off = OptionUpdates::new(None, 1);
    off.note(0, at_ns(0));
    assert!(ok(&off, 0));
}

/// Built from the config, the check is always there.
#[test]
fn test_chain_params_from_config_always_carry_the_check() {
    let config = tickvault_common::config::LiveFillConfig::default();
    assert_eq!(ChainParams::from(&config).option_updates, LIMITS);
}

/// An order already held for its fill is not judged again: whatever ends it,
/// it is not this rule.
#[test]
fn test_an_order_already_held_is_not_judged_again() {
    let mut c = chain_with(LIMITS, 2);
    run(&mut c, (0, DECIDE_MS), &every(500, 0, DECIDE_MS));
    assert_eq!(decide(&mut c, 2, IntentKind::Entry, Side::Buy).0, 1);
    // The option goes silent at once.
    run(&mut c, (DECIDE_MS, DECIDE_MS + 70_000), &[]);
    assert_eq!(c.held_orders(), 0);
    let mut out = Vec::new();
    c.drain_outputs(|o| out.push(o));
    assert!(!out.is_empty());
    for (_, _, reason) in events(&out) {
        assert!(!reason.is_some_and(|r| r.starts_with(REASON_OPTION_NOT_UPDATING)));
    }
}

/// The rule read backwards from the decision: never more than 5 s without a
/// packet until 10 s back.
fn updating(arrivals: &[i64]) -> bool {
    let mut at = DECIDE_MS;
    for p in arrivals.iter().rev().filter(|p| **p <= DECIDE_MS) {
        if at - p > 5_000 {
            return false;
        }
        if *p <= DECIDE_MS - 10_000 {
            return true;
        }
        at = *p;
    }
    false
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(96))]

    /// For any pattern of packets: an entry goes out exactly while the option
    /// is updating, and an exit is NEVER touched: it writes the same rows
    /// with the check as without it, long or short.
    #[test]
    fn proptest_an_exit_is_never_refused_and_an_entry_follows_the_rule(
        start in 0i64..3_000,
        gaps in proptest::collection::vec(
            prop_oneof![20 => 0i64..3_000, 1 => 3_000i64..9_000, 1 => 20_000i64..60_000],
            0..160,
        ),
        short in any::<bool>(),
    ) {
        let mut at = start;
        let mut arrivals = vec![start];
        for g in gaps {
            at += g;
            arrivals.push(at);
        }
        prop_assert_eq!(entry_after(&arrivals).is_none(), updating(&arrivals));

        let (shares, side) = if short { (-10, Side::Buy) } else { (10, Side::Sell) };
        let exit = |limits: Option<UpdateLimits>| {
            let mut c = chain_with(limits, 2);
            run(&mut c, (0, DECIDE_MS), &arrivals);
            hold(&mut c, shares);
            decide(&mut c, 2, IntentKind::Exit, side)
        };
        let judged = exit(LIMITS);
        prop_assert_eq!(&judged, &exit(None));
        prop_assert_eq!(judged.0, 1, "the exit is held for its fill: {:?}", judged.1);
    }
}
