//! Ratchet: the closing-auction scheduler uses the three steps that keep its
//! daily receipt honest (2026-12-24): it charges a start inside the window,
//! waits for saves still on their way, and looks for the receipt of a day it
//! did not see end.
//!
//! The scheduler is an endless loop on the wall clock, so a test cannot run
//! it. The behaviour halves are
//! `test_regression_charge_late_start_reports_a_start_inside_the_window`,
//! `test_regression_wait_until_accounted_gives_a_slow_save_time` and
//! `test_regression_settle_day_receipt_writes_exactly_one_when_none_is_there`.
//!
//! HONEST LIMIT: a text scan of one function. It proves the calls and their
//! order, not what they do.

use std::path::PathBuf;

/// The body of `run_cas_scheduler`.
fn scheduler() -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/dhan_feed_stack/cas.rs");
    let src = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
    let from = src
        .find("async fn run_cas_scheduler(")
        .expect("the scheduler");
    let body = &src[from..];
    let end = body.find("\n}\n").expect("its last line");
    body[..end].to_owned()
}

/// Where `needle` stands in `code`; it must stand there exactly once.
fn at(code: &str, needle: &str) -> usize {
    assert_eq!(code.matches(needle).count(), 1, "{needle}");
    code.find(needle).expect("counted above")
}

#[test]
fn the_scheduler_charges_a_late_start_before_its_first_look() {
    let code = scheduler();
    let charged = at(&code, "coverage.charge_late_start(sched.subscribe_sod");
    assert!(at(&code, "let mut coverage = OverlayCoverage::default();") < charged);
    // After the last subscribe answer, so a slow answer counts too.
    assert!(at(&code, "stage = \"cas_subscribe_send_timeout\"") < charged);
    assert!(charged < at(&code, "let mut last_look = "));
}

#[test]
fn the_scheduler_waits_for_the_counters_before_it_judges_the_day() {
    let code = scheduler();
    let settled = at(&code, "sleep_or_closed(&tx, CAS_AUDIT_SETTLE).await;");
    let waited = at(&code, "wait_until_accounted(\n");
    let judged = at(&code, "let end_snap = cas_live_snapshot();");
    assert!(settled < waited && waited < judged);
    let wait = &code[waited..judged];
    for part in [
        "tx.is_closed()",
        "cas_shutdown_requested()",
        ".has_conservation_mismatch()",
        "ACCOUNT_POLLS_MAX",
    ] {
        assert!(wait.contains(part), "{part}");
    }
}

/// Only for a day this process did not finish itself, only past the window,
/// and latched only once it was settled.
#[test]
fn the_scheduler_looks_for_the_receipt_once_the_window_is_over() {
    let code = scheduler();
    let past = at(&code, "|| now_sod >= sched.unsubscribe_sod {");
    let branch = code[past..]
        .split_once("continue;")
        .expect("ends the pass")
        .0;
    let asked = at(
        branch,
        "&& receipt::settle_after_restart(&questdb, today).await",
    );
    for before in [
        "completed_session_day_ist != sched.session_day_ist",
        "receipt_settled_day_ist != sched.session_day_ist",
    ] {
        assert!(at(branch, before) < asked, "{before}");
    }
    assert!(asked < at(branch, "receipt_settled_day_ist = sched.session_day_ist;"));
}

/// After an 805 the auction is asked for again: both subscribe answers are
/// read, and the window loop asks once the main feed has recovered. The
/// behaviour halves are the tests of `dhan_feed_stack/cas/halted_retry.rs`.
#[test]
fn the_scheduler_reads_both_answers_and_asks_again_inside_the_window() {
    let code = scheduler();
    assert_eq!(code.matches("halted_retry.note(&outcome);").count(), 2);
    let window = &code[at(&code, "let mut late_above_cap_retried = false;")
        ..at(&code, "let mut channel_closed_at_unsub")];
    for needle in [
        "halted_retry.due(",
        "take_cas_replay_halted(sched.session_day_ist)",
        "main_feed_overflow_widen_permitted()",
        "pending_ack = Some(rx);",
        "halted_retry.applied_before = applied_subscribed;",
        "applied_subscribed = halted_retry.applied_before;",
    ] {
        assert!(window.contains(needle), "{needle}");
    }
}

/// A standing latch ends the pass before anything is asked. Behaviour half:
/// `test_regression_a_refused_auction_stays_latched_until_the_file_is_removed`.
#[test]
fn test_the_scheduler_asks_nothing_while_the_latch_stands() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/dhan_feed_stack/cas.rs");
    let src = std::fs::read_to_string(&path).expect("the scheduler's file");
    let production = src.split("\n#[cfg(test)]\nmod tests").next().expect("code");
    let (spawner, body) = production
        .split_once("async fn run_cas_scheduler(")
        .expect("the scheduler");
    assert!(spawner.contains("() = plan_latch::keep_refusals_on_disk() => {}"));
    let (before_latch, after) = body
        .split_once("plan_latch::standing(Path::new(plan_latch::CAS_PLAN_LATCH_PATH))")
        .expect("the latch is read");
    assert!(before_latch.contains("if now_sod < sched.subscribe_sod {"));
    assert!(!before_latch.contains("LiveSubscriptionCommand::CasSubscribe {"));
    let (branch, rest) = after.split_once("            continue;\n").expect("ends");
    assert!(branch.contains("plan_latch::note_day_not_asked("));
    assert!(branch.contains("completed_session_day_ist = sched.session_day_ist;"));
    assert!(rest.contains("LiveSubscriptionCommand::CasSubscribe {"));
}
