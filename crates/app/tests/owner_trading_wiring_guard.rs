//! Source scans pinning where the owner's trading buttons are read, so a
//! refactor cannot make a stop block an exit, start the app before the saved
//! stop is read, or put the buttons on the tick path.

const CHAIN: &str = include_str!("../src/live_fill/chain.rs");
const LIVE_FILL_MOD: &str = include_str!("../src/live_fill/mod.rs");
const RUNTIME: &str = include_str!("../src/order_runtime.rs");
const RUNTIME_ARM: &str = include_str!("../src/order_runtime_live_fill.rs");
const TRACKER: &str = include_str!("../src/order_runtime_tracker.rs");
const BASE_TOML: &str = include_str!("../../../config/base.toml");

/// One line, single spaces: a rustfmt reflow never trips a scan.
fn flat(src: &str) -> String {
    src.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn at(src: &str, needle: &str) -> usize {
    let found = src.matches(needle).count();
    assert_eq!(found, 1, "`{needle}` found {found} times");
    src.find(needle).unwrap_or_default()
}

/// Every entry gate names the exit exemption in the same condition.
#[test]
fn an_exit_is_never_asked() {
    let chain = flat(CHAIN);
    at(
        &chain,
        "if intent.kind != IntentKind::Exit && let Some(b) = self.owner.entry_block(",
    );
    at(
        &chain,
        "if !order.meta.exit && let Some(b) = self.owner.entry_block(",
    );
    assert_eq!(chain.matches("self.owner.entry_block(").count(), 2);
    let arm = flat(RUNTIME_ARM);
    at(
        &arm,
        "if !x.exit && let Some(reason) = owner_refusal(ctx.owner, &x)",
    );
    let tracker = flat(TRACKER);
    let plan = &tracker[at(&tracker, "fn plan_send(")..];
    let reducing = plan.find("reduc").unwrap_or(usize::MAX);
    let gate = plan.find("ctx.owner.is_stopped()").unwrap_or_default();
    assert!(
        reducing < gate,
        "an exit is planned before the stop is read"
    );
}

/// The saved stop is read before an engine can be chosen and run.
#[test]
fn the_saved_stop_is_read_before_the_engine_starts() {
    let m = flat(LIVE_FILL_MOD);
    assert!(
        at(&m, "crate::owner_trading::boot(config);") < at(&m, "let engine = select_engine();")
    );
}

/// The runtime acts on the buttons on its one-second tick AND immediately
/// after the 16:00 IST daily reset (Wave 44: preserves an active owner Stop
/// across reset without losing the risk halt), before it publishes what it
/// wants marked, and the self-test respects a stop.
#[test]
fn the_runtime_acts_on_its_housekeeping_tick() {
    let prod = RUNTIME.split("\n#[cfg(test)]").next().unwrap_or(RUNTIME);
    let r = flat(prod);
    assert_eq!(
        r.matches("owner_arm::drive_owner(").count(),
        2,
        "`owner_arm::drive_owner(` must appear exactly twice in production order_runtime.rs \
         (housekeeping tick + immediately after owner_sync.on_daily_reset())"
    );
    at(&r, "owner_sync.on_daily_reset(); owner_arm::drive_owner(");
    // Before the entry, when a stop calls an open entry off, and in the
    // tracker's own skip.
    assert_eq!(
        r.matches("SKIP_OUTCOME_OWNER_STOP, SKIP_TEXT_OWNER_STOP")
            .count(),
        3
    );
}

/// Nothing changes a paper order until the owner switches the buttons on.
#[test]
fn the_buttons_ship_switched_off() {
    let toml = flat(BASE_TOML);
    assert_eq!(toml.matches("[trading_control] enabled = false").count(), 1);
}
