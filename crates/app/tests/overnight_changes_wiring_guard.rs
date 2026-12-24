//! Source scans pinning where the overnight gate is armed and asked, so a
//! refactor cannot start the paper chain ahead of the switch, move the check
//! past its "is this an entry" test (an exit must never be refused), or turn
//! a finding into a page.

const REST_STACK: &str = include_str!("../src/dhan_rest_stack.rs");
const CHAIN: &str = include_str!("../src/live_fill/chain.rs");
const GATE: &str = include_str!("../src/overnight_changes/mod.rs");
const COMPARE: &str = include_str!("../src/overnight_changes/compare.rs");
const JOB: &str = include_str!("../src/overnight_changes/job.rs");

/// `needle`'s offset in `src`, which must hold it exactly once.
fn once(src: &str, needle: &str) -> usize {
    assert_eq!(src.matches(needle).count(), 1, "`{needle}`");
    src.find(needle).unwrap_or(0)
}

#[test]
fn the_switch_is_armed_before_the_paper_chain_boots() {
    let spawn = once(REST_STACK, "crate::overnight_changes::job::spawn(");
    assert!(spawn < once(REST_STACK, "crate::live_fill::boot("));
    let body = &JOB[once(JOB, "pub fn spawn(")..];
    let arm = body.find("gate.set_blocking(").expect("arm");
    assert!(arm < body.find("tokio::spawn(").expect("spawn"));
}

#[test]
fn the_chain_asks_only_for_entries() {
    let at = once(CHAIN, "self.overnight");
    let lead = &CHAIN[at.saturating_sub(300)..at];
    assert!(lead.contains("intent.kind != IntentKind::Exit"), "{lead}");
}

#[test]
fn the_check_never_pages_and_never_places_an_order() {
    for src in [GATE, COMPARE, JOB] {
        for banned in ["error!(", "NotificationEvent", "place_order", "dry_run"] {
            assert!(!src.contains(banned), "{banned}");
        }
    }
}
