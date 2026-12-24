//! Market-wide halt wiring guard: source scans pinning where the halt is fed,
//! decided and read, so a refactor cannot let it touch an exit, a real order
//! or a feed check that is not about silence.

const CHAIN: &str = include_str!("../src/live_fill/chain.rs");
const HALT: &str = include_str!("../src/live_fill/chain_halt.rs");
const WATCHER: &str = include_str!("../src/market_halt/watcher.rs");
const STACK: &str = include_str!("../src/dhan_rest_stack.rs");
const LTT_FEED: &str = include_str!("../src/dhan_feed_stack/ltt_feed.rs");
const PAGE: &str = include_str!("../src/dhan_feed_stack/feed_time_page.rs");
const SWEEP: &str = include_str!("../src/dhan_feed_stack/silence_sweep.rs");
const CALENDAR: &str = include_str!("../../core/src/websocket/silence_calendar.rs");
const BASE: &str = include_str!("../../../config/base.toml");

fn at(src: &str, needle: &str) -> usize {
    src.find(needle)
        .unwrap_or_else(|| panic!("`{needle}` not found"))
}

#[test]
fn entries_only_and_after_the_feed_time_gates() {
    let decide = &CHAIN[at(CHAIN, "fn decide(&mut self")..];
    let gate = at(
        decide,
        "if intent.kind != IntentKind::Exit\n            && let Some(why) = self.halt_refuses_entry(",
    );
    assert!(at(decide, "REASON_FEED_TIME_ALARM") < gate);
    assert!(gate < at(decide, "self.taints.taint_of_except("));
    let filled = &CHAIN[at(CHAIN, "Finished::Filled {")..];
    let gate = at(
        filled,
        "if !order.meta.exit\n                    && let Some(why) =",
    );
    assert!(at(filled, "self.safety.blocked_on(self.day)") < gate);
    assert!(gate < at(filled, "self.net_shares.get_mut"));
    assert_eq!(CHAIN.matches("halt_refuses_entry(").count(), 2);
}

#[test]
fn the_watcher_boots_before_the_chain_and_is_fed_by_live_packets_only() {
    let boot = at(STACK, "crate::market_halt::watcher::boot(&params.config)");
    assert!(boot < at(STACK, "crate::live_fill::boot(&params.config)"));
    let observe = &LTT_FEED[at(LTT_FEED, "fn ltt_observe(")..];
    let replay_out = at(observe, "frame.connection_index == u8::MAX");
    assert!(replay_out < at(observe, "crate::market_halt::INPUTS.note_tick("));
}

#[test]
fn only_the_silence_checks_stand_down() {
    let scan = &PAGE[at(
        PAGE,
        "pub(super) fn scan(&mut self, ingest: &mut LiveIngest)",
    )..];
    let pause = at(scan, "silence_checks_paused()");
    assert!(at(scan, "self.episode.b_streak = 0;") > pause);
    assert!(!scan[..at(scan, "\n    }\n")].contains("a_streak"));
    let judge = &SWEEP[at(SWEEP, "pub(super) fn judge(")..];
    assert!(at(judge, "silence_checks_paused()") < at(judge, "error!("));
    assert!(CALENDAR.contains("market_halt::SWITCH"));
    let supervisor = include_str!("../../core/src/websocket/pool_supervisor.rs");
    assert!(
        !supervisor.contains("market_halt"),
        "close codes and pings never read the halt"
    );
}

#[test]
fn no_page_no_order_and_off_in_the_tracked_config() {
    for src in [HALT, WATCHER] {
        for banned in [
            "trigger_halt",
            "place_order",
            "cancel_order",
            "NotificationEvent",
        ] {
            assert!(!src.contains(banned), "{banned}");
        }
    }
    let section = &BASE[at(BASE, "\n[market_halt]\n")..];
    for line in [
        "guard_paper_orders = false",
        "pause_silence_checks = false",
        "rules_source = \"\"",
    ] {
        assert!(section.contains(line), "{line}");
    }
}
