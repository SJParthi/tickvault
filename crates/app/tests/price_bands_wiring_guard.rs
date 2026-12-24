//! Where `[price_bands]` is wired into the running process. Each call sits in
//! a loop or a download no unit test can drive; the behaviour behind them is
//! tested in `crates/app/src/price_bands/` and `live_fill/chain_price_tests.rs`.

const DRAIN: &str = include_str!("../src/dhan_feed_stack.rs");
const REST_STACK: &str = include_str!("../src/dhan_rest_stack.rs");
const UNIVERSE: &str = include_str!("../src/dhan_universe.rs");
const CHAIN: &str = include_str!("../src/live_fill/chain.rs");
const BANDS: &str = include_str!("../src/price_bands/mod.rs");

fn at(src: &str, what: &str) -> usize {
    src.find(what)
        .unwrap_or_else(|| panic!("`{what}` not found"))
}

/// The drain hands over its own price store, and each stock's previous close
/// only after the trading-day check.
#[test]
fn the_drain_shares_its_prices_and_each_stocks_previous_close() {
    at(
        DRAIN,
        "price_bands::share_spot_prices(&spot_prices_for_attach)",
    );
    let body = &DRAIN[at(DRAIN, "fn record_prev_close_from_tick(")..];
    let day_check = at(
        body,
        "!= self.spot_prices.trading_day()\n        {\n            self.prev_close_wrong_day",
    );
    assert!(day_check < at(body, "price_bands::share_stock_close("));
}

/// The option chain reads the very store the drain hands over. The shared gate
/// does not exist in a test build, so the two one-line bodies are pinned here.
#[test]
fn test_shared_spot_prices_reads_the_store_the_drain_hands_over() {
    let set = &BANDS[at(BANDS, "pub fn share_spot_prices(")..];
    let read = at(set, "fn shared_spot_prices(");
    assert!(at(set, "default_gate().set_spot_prices(store);") < read);
    let body = &set[read..];
    assert!(at(body, "default_gate().spot.load_full()") < at(body, "\n}\n"));
}

/// The switches are set before the paper chain can decide an order.
#[test]
fn test_spawn_is_called_before_the_paper_chain_boots() {
    assert!(
        at(REST_STACK, "crate::price_bands::job::spawn(")
            < at(REST_STACK, "crate::live_fill::boot(")
    );
}

/// The master's text goes in where the download still has it.
#[test]
fn test_save_stock_watch_is_called_before_the_master_text_is_dropped() {
    assert!(
        at(UNIVERSE, "price_bands::stock_watch::save_stock_watch(date")
            < at(UNIVERSE, "drop(master_csv);")
    );
}

/// Every order of the chain gets its limit from the price rules, and only
/// there.
#[test]
fn the_chain_prices_every_order_through_the_price_rules() {
    assert_eq!(CHAIN.matches("self.price_limits.price(").count(), 1);
    assert!(!CHAIN.contains("marketable_limit("));
}

/// The morning check's notes come from the same text. What they hold is tested
/// in `premarket/master_notes_tests.rs`.
#[test]
fn test_save_master_notes_is_called_before_the_master_text_is_dropped() {
    let call = "premarket::master_notes::save_master_notes(date, &master_csv.body, not_todays)";
    assert!(at(UNIVERSE, call) < at(UNIVERSE, "drop(master_csv);"));
}
