//! The watch over a hanging start (`boot_deadline`) is started, and every long
//! boot step says that it still moves: without those a healthy start would be
//! ended (2026-12-24).
//!
//! The behaviour halves are the tests of `boot_deadline.rs` and
//! `test_notify_systemd_ready_ends_the_watch` here.
//!
//! HONEST LIMIT: `main` and the waits for QuestDB cannot be staged in a test,
//! so for them this is a text scan. It proves the calls and their place.

use std::path::Path;

/// A source file of the app without its whole-line comments.
fn code(rel: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("src").join(rel);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()))
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// What follows `head` up to the end of its function.
fn body<'a>(code: &'a str, head: &str) -> &'a str {
    let (_, tail) = code.split_once(head).expect(head);
    tail.split("\n}").next().unwrap_or_default()
}

/// The start is over the moment systemd is told: the watch then lets go.
#[test]
fn test_notify_systemd_ready_ends_the_watch() {
    assert!(!tickvault_storage::boot_progress::is_ready());
    tickvault_app::infra::notify_systemd_ready();
    assert!(tickvault_storage::boot_progress::is_ready());
}

#[test]
fn the_watch_starts_after_the_one_shot_subcommands_and_before_the_boot() {
    let main = code("main.rs");
    let at = |needle: &str| main.find(needle).expect(needle);
    // After the one-shot subcommands: a repair may run for hours.
    assert!(at("day_repair::run_cli(") < at("boot_deadline::start()"));
    assert!(at("boot_deadline::start()") < at("std::panic::set_hook("));
}

#[test]
fn every_long_boot_wait_notes_progress() {
    const NOTE: &str = "tickvault_storage::boot_progress::note();";
    let ddl = code("candle_ddl_boot.rs");
    for head in ["run_candle_ddl_at_boot(", "run_live_table_ddl_at_boot("] {
        let step = "let _step = tickvault_storage::boot_progress::bounded_step();";
        let head = format!("pub async fn {head}");
        assert!(body(&ddl, &head).contains(step), "{head}");
    }
    for attempts in ["CANDLE_ENSURE_ATTEMPTS {", "LIVE_TABLE_DDL_ATTEMPTS {"] {
        let (_, pass) = ddl.split_once(attempts).expect(attempts);
        assert!(pass.trim_start().starts_with(NOTE), "{attempts}");
    }
    // This wait may last until 09:10 IST; each poll is a sign of life.
    let universe = code("dhan_live_universe.rs");
    let wait = body(&universe, "pub async fn await_mapping_artifact(");
    let (_, poll) = wait.split_once("< end_ist {").expect("the poll loop");
    assert!(poll.trim_start().starts_with(NOTE));
}
