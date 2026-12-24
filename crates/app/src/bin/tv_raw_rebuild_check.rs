//! `tv-raw-rebuild-check`: proves (or disproves) that a recorded day of
//! `market_depth_book` or `tick_quotes` can be rebuilt exactly from the raw
//! write-ahead-log copy (owner Quote 68 step 5). Usage, exit codes and honest
//! limits: `tickvault_app::raw_rebuild`.
//!
//! Offline and read-only: it writes only to the new local folder it is given.
#![cfg_attr(not(test), deny(unsafe_code))]
#![cfg_attr(not(test), deny(clippy::unwrap_used))]
#![cfg_attr(not(test), deny(clippy::expect_used))]
#![deny(clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro)]
#![deny(unused_must_use)]

fn main() {
    let args: Vec<String> = std::env::args().collect();
    std::process::exit(tickvault_app::raw_rebuild::run_cli(&args));
}
