//! Charges on every paper order and profit after charges (feature item 31,
//! 2026-12-24). Paper only: nothing here reaches a broker.
//!
//! - [`rates`]: the dated price list, checked, chosen by segment and day;
//! - [`bill`]: one contract's day, priced line by line in whole paise;
//! - [`ledger`]: the running books the risk engine reads;
//! - [`lot_cost`]: what one lot costs in full, for the pages.
//!
//! # What it follows
//!
//! The day method brutex publishes for one client, one contract, one day:
//! Rs 20 for each executed order however many fills it took; the exchange and
//! SEBI fees on premium turnover, each rounded half up to the paisa; STT on
//! premium sold and stamp duty on premium bought, each to the paisa and then
//! once for the day to the rupee; GST on brokerage + exchange + SEBI fee. Our
//! own code, from the same public circulars; no brutex code is used.
//!
//! # Where it differs from brutex
//!
//! - Options only. Futures and shares are REFUSED, never priced at zero.
//! - No exercise tax at expiry and no broker square-off fee: a paper position
//!   is never exercised and never squared off by the broker.
//! - Rounding is per contract per day. A real contract note rounds STT and
//!   stamp once across all contracts, so it can differ by about a rupee for
//!   each contract.
//! - Dhan's web calculator leaves the SEBI fee out of the GST base; this
//!   includes it (a paisa or so).
//!
//! # Complexity
//!
//! Nothing per tick. Per fill: at most `MAX_RATE_CARDS` compares, a few hash
//! probes and two fixed sets of integer products. Reading the total: O(1).

pub mod bill;
#[cfg(test)]
mod brutex_golden_tests;
pub mod ledger;
pub mod lot_cost;
pub mod rates;
