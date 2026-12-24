//! The option chain and the morning check only show (owner, 2026-12-24). This
//! guard fails the build when an order-side file starts to read them, or when
//! the calls no unit test can drive (the drain, the boot) move or go.

use std::path::{Path, PathBuf};

const LTT_FEED: &str = include_str!("../src/dhan_feed_stack/ltt_feed.rs");
const REST_STACK: &str = include_str!("../src/dhan_rest_stack.rs");
const BASE: &str = include_str!("../../../config/base.toml");

fn at(src: &str, what: &str) -> usize {
    src.find(what)
        .unwrap_or_else(|| panic!("`{what}` not found"))
}

fn rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries = std::fs::read_dir(dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display()));
    for path in entries.flatten().map(|e| e.path()) {
        if path.is_dir() {
            rs_files(&path, out);
        } else if path.extension().is_some_and(|x| x == "rs") {
            out.push(path);
        }
    }
}

/// What an order-side file may not name.
fn names_a_page_only_part(source: &str) -> bool {
    [
        "::option_chain",
        "option_chain::",
        "{option_chain",
        " option_chain,",
        "latest_option_chain",
        "premarket",
        "latest_morning_check",
    ]
    .iter()
    .any(|name| source.contains(name))
}

#[test]
fn no_order_risk_or_strategy_file_reads_the_chain_or_the_morning_check() {
    let app = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rs_files(&app.join("live_fill"), &mut files);
    rs_files(&app.join("../../trading/src"), &mut files);
    // What a paper entry asks before it is allowed.
    for gate in [
        "contract_quality",
        "expiry_settlement",
        "fno_ban",
        "market_halt",
        "overnight_changes",
        "price_bands",
    ] {
        rs_files(&app.join(gate), &mut files);
    }
    files.extend(
        [
            "contract_clock_book.rs",
            "contract_facts.rs",
            "exit_execution.rs",
            "freeze_limits.rs",
            "owner_trading.rs",
            "restart_holding.rs",
            "strike_rules_boot.rs",
            "trade_safety.rs",
        ]
        .map(|name| app.join(name)),
    );
    let order_side = std::fs::read_dir(&app)
        .expect("crates/app/src")
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("order_") || n.starts_with("live_order"))
        });
    files.extend(order_side);
    assert!(files.len() > 60, "only {} files scanned", files.len());
    for asked in [
        "contract_quality/gate.rs",
        "live_fill/chain.rs",
        "trade_safety.rs",
    ] {
        assert!(files.iter().any(|f| f.ends_with(asked)), "{asked}");
    }
    for file in files {
        let source = std::fs::read_to_string(&file).expect("readable");
        assert!(
            !names_a_page_only_part(&source),
            "{} reads a part that only shows",
            file.display()
        );
    }
}

#[test]
fn the_scan_bites() {
    assert!(names_a_page_only_part(
        "use tickvault_common::option_chain::latest_option_chain;"
    ));
    assert!(names_a_page_only_part("crate::premarket::collect(&m)"));
    assert!(names_a_page_only_part(
        "use tickvault_common::{moneyness, option_chain, types};"
    ));
    // A test helper of that name is not a path to it.
    assert!(!names_a_page_only_part("let mut c = option_chain(gate);"));
}

/// Replayed and unstamped frames never reach the tap; options of both
/// exchanges do, before the watcher's own segment check.
#[test]
fn the_drain_offers_live_stamped_packets_only() {
    let observe = &LTT_FEED[at(LTT_FEED, "fn ltt_observe(")..];
    let tap = at(observe, "crate::option_chain::tap::TAP.offer(");
    assert!(at(observe, "frame.connection_index == u8::MAX") < tap);
    assert!(at(observe, "!self.frame_receipt_is_wal_stamp") < tap);
    assert!(at(observe, "return;") < tap);
    assert!(tap < at(observe, "SEGMENT_IDX_I | SEGMENT_NSE_EQ"));
    assert_eq!(LTT_FEED.matches("TAP.offer(").count(), 1);
}

/// `option_chain::spawn` and `premarket::spawn` run once, at boot.
#[test]
fn test_spawn_of_both_is_called_once_and_the_switches_are_written_down() {
    for call in [
        "crate::option_chain::save::spawn(&params.config);",
        "crate::option_chain::spawn(&params.config, &params.calendar);",
        "crate::premarket::spawn(&params.config, &params.calendar);",
    ] {
        assert_eq!(REST_STACK.matches(call).count(), 1, "{call}");
    }
    let section = &BASE[at(BASE, "\n[option_chain]\n")..];
    for key in ["enabled = ", "old_after_secs = ", "morning_lines = "] {
        at(section, key);
    }
}
