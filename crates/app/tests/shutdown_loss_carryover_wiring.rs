//! What a stop loses while closing must reach the next start's counters
//! (2026-12-24). The two ends sit in the process's stop sequence and in the
//! endless metrics tally thread, which no test can drive, so their places are
//! pinned here. The behaviour is tested beside the code
//! (`test_regression_a_stops_losses_reach_the_next_starts_counters_once`).

use tickvault_app::observability::TICKS_LOST_TALLY_INTERVAL;
use tickvault_app::shutdown_loss_carryover::CARRYOVER_AFTER_TALLIES;

fn source(file: &str) -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src")
        .join(file);
    std::fs::read_to_string(&path).unwrap_or_else(|err| panic!("{}: {err}", path.display()))
}

#[test]
fn test_save_at_stop_runs_after_the_frame_log_is_closed() {
    let main = source("main.rs");
    let at = |needle: &str| {
        assert_eq!(main.matches(needle).count(), 1, "{needle}");
        main.find(needle).unwrap_or_default()
    };
    let frame_log =
        at("spill.shutdown(tickvault_storage::ws_frame_spill::WAL_SPILL_SHUTDOWN_BUDGET)");
    let save = at("shutdown_loss_carryover::save_at_stop(final_signal);");
    let stopped = at("info!(\"tickvault stopped\");");
    assert!(frame_log < save && save < stopped);
}

#[test]
fn test_remember_metrics_and_add_previous_stop_losses_run_from_the_metrics_tally() {
    let tally = source("observability.rs");
    assert!(tally.contains("shutdown_loss_carryover::remember_metrics(&handle);"));
    assert!(tally.contains("shutdown_loss_carryover::add_previous_stop_losses();"));
    // `/metrics` is read every 60 s, and the first reading of a series is only
    // its baseline: two readings must have passed.
    let wait = TICKS_LOST_TALLY_INTERVAL * CARRYOVER_AFTER_TALLIES;
    assert!(wait.as_secs() > 2 * 60, "{wait:?}");
}
