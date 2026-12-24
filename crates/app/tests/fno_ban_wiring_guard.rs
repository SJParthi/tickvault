//! Source scans pinning where the F&O ban list is armed and asked, so a
//! refactor cannot start the paper chain ahead of the switch, move a check
//! past its "is this an entry" test (an exit must never be refused), or turn
//! the list into a page.

const REST_STACK: &str = include_str!("../src/dhan_rest_stack.rs");
const CHAIN: &str = include_str!("../src/live_fill/chain.rs");
const RUNTIME_ARM: &str = include_str!("../src/order_runtime_live_fill.rs");
const TRACKER: &str = include_str!("../src/order_runtime_tracker.rs");
const GATE: &str = include_str!("../src/fno_ban/mod.rs");
const JOB: &str = include_str!("../src/fno_ban/job.rs");

/// The production half of a file.
fn prod(src: &str) -> &str {
    src.split("#[cfg(test)]\nmod tests")
        .next()
        .and_then(|s| s.split("#[cfg(test)]\npub(crate) mod tests").next())
        .unwrap_or(src)
}

/// `needle`'s offset in `src`, which must hold it exactly once.
fn once(src: &str, needle: &str) -> usize {
    assert_eq!(src.matches(needle).count(), 1, "`{needle}`");
    src.find(needle).unwrap_or(0)
}

#[test]
fn the_switch_is_armed_before_the_paper_chain_boots() {
    let spawn = once(REST_STACK, "crate::fno_ban::job::spawn(");
    let boot = once(REST_STACK, "crate::live_fill::boot(");
    assert!(spawn < boot);
    let body = &prod(JOB)[once(prod(JOB), "pub fn spawn(")..];
    let arm = body.find("gate.set_blocking(").expect("arm");
    assert!(arm < body.find("tokio::spawn(").expect("spawn"));
}

#[test]
fn every_check_asks_only_for_entries() {
    let chain = prod(CHAIN);
    let at = once(chain, "self.ban");
    let lead = &chain[at.saturating_sub(400)..at];
    assert!(
        lead.contains("intent.kind != IntentKind::Exit"),
        "the chain asks for entries only: {lead}"
    );
    let arm = prod(RUNTIME_ARM);
    let at = once(arm, "= entry_on_ban_list(ctx.ban, &x)");
    let lead = &arm[at.saturating_sub(80)..at];
    assert!(lead.contains("if !x.exit"), "{lead}");
    let tracker = prod(TRACKER);
    let at = once(tracker, "ctx.ban.refuses(");
    let exit_branch = once(tracker, "if reduces_position(shape.side, net) {");
    assert!(exit_branch < at, "an exit returns before the ban list");
}

#[test]
fn the_ban_list_never_pages_and_never_places_an_order() {
    for src in [prod(GATE), prod(JOB)] {
        assert!(!src.contains("error!("), "log only, no page");
        assert!(!src.contains("NotificationEvent"));
        assert!(!src.contains("place_order"));
        assert!(!src.contains("dry_run"));
    }
}
