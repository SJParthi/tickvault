//! The holiday gate's quiet Muhurat stop (2026-12-24) must agree with the
//! start watchdog that starts the box for the session: the same lead time, and
//! no holiday-stop marker, which that watchdog obeys.

use tickvault_app::holiday_gate::MUHURAT_BOX_START_LEAD_SECS;

fn read(rel: &str) -> String {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    std::fs::read_to_string(root.join(rel)).unwrap_or_else(|e| panic!("read {rel}: {e}"))
}

#[test]
fn the_gate_and_the_start_watchdog_use_one_muhurat_lead() {
    let source = read("crates/aws-lambdas/src/muhurat_window.rs");
    let minutes: u32 = source
        .split_once("pub const MUHURAT_BOX_START_LEAD_MINUTES: i64 = ")
        .and_then(|(_, tail)| tail.split_once(';'))
        .expect("the watchdog's lead constant")
        .0
        .parse()
        .expect("a number");
    assert_eq!(minutes * 60, MUHURAT_BOX_START_LEAD_SECS);
}

#[test]
fn the_quiet_muhurat_stop_writes_no_marker_and_sends_no_page() {
    let source = read("crates/app/src/holiday_gate.rs");
    let body = |name: &str| {
        let (_, tail) = source
            .split_once(&format!("async fn {name}("))
            .unwrap_or_else(|| panic!("fn {name}"));
        tail.split_once("\n}\n").expect("end of fn").0.to_string()
    };
    for name in ["stop_until_muhurat", "issue_stop"] {
        let body = body(name);
        assert!(!body.contains("put_parameter"), "{name} writes the marker");
        assert!(!body.contains(".publish()"), "{name} sends a page");
    }
    // The watchdog's Muhurat check really refuses on today's marker.
    let watchdog = read("crates/aws-lambdas/src/start_watchdog.rs");
    let (_, check) = watchdog
        .split_once("async fn run_muhurat_check<")
        .expect("the Muhurat check");
    assert!(
        check
            .split_once("\n}\n")
            .expect("end of fn")
            .0
            .contains("holiday_stop_is_today(")
    );
}
