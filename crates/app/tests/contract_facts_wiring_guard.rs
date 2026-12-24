//! The contract facts must reach their readers. Until 2026-12 `main` created
//! the profit rows' label index and dropped it, so every row would have said
//! "n/a"; each call below is one that could go missing the same way with every
//! unit test still green. The behaviour behind each call is tested in
//! `src/contract_facts_tests.rs` and `src/contract_facts_boot_tests.rs`.

const MAIN: &str = include_str!("../src/main.rs");
const WRITER: &str = include_str!("../src/live_order_events_boot.rs");
const ARM: &str = include_str!("../src/order_runtime_live_fill.rs");
const LIVE_FILL: &str = include_str!("../src/live_fill/mod.rs");
const BOOT: &str = include_str!("../src/contract_facts_boot.rs");

#[test]
fn test_main_calls_spawn_with_the_label_index() {
    assert_eq!(MAIN.matches("contract_facts_boot::spawn(legs,").count(), 1);
    assert!(!MAIN.contains("let _ = leg_identity_index;"));
}

/// The daily task judges the labels by the day they carry, never by the file
/// it read itself (`test_drop_stale_labels_judges_the_day_the_labels_carry`).
#[test]
fn test_the_table_task_drops_another_days_labels() {
    let task = &BOOT[BOOT.find("async fn run_table_task").expect("the task")..];
    assert!(task.contains("drop_stale_labels(&index, today);"));
}

#[test]
fn test_order_rows_and_paper_orders_read_the_facts() {
    assert!(WRITER.contains("contract_facts::event_contract(&row)"));
    let check = ARM
        .find("contract_facts::paper_order_expiry(")
        .expect("the entry check");
    let place = ARM
        .find("place_in_pieces(oms, request)")
        .expect("the place");
    assert!(check < place, "checked before the order is placed");
}

#[test]
fn test_the_sheet_is_handed_over_before_the_chain_starts() {
    let boot = &LIVE_FILL[LIVE_FILL.find("pub fn boot(").expect("boot")..];
    let sheet = boot.find("hand_over_contract_sheet(").expect("the sheet");
    let start = boot.find("start_chain(").expect("the start");
    assert!(sheet < start);
}
