#![cfg(test)]
//! Shared pieces of the chain's tests.

use chrono::NaiveDate;

use super::ContractKey;
use super::tap::{ChainPacket, PacketKind};
use crate::contract_facts::tests::{calendar, day, option};
use crate::contract_facts::{ContractFactsDay, build_contract_facts};
use crate::dhan_contract_universe::ContractRow;

/// The first id of the NIFTY test chains.
pub(super) const NIFTY_IDS: u64 = 101;
pub(super) const NS: i64 = 1_000_000_000;

pub(super) fn today() -> NaiveDate {
    day(2026, 12, 24)
}

/// 10:00:00 IST of the test day, IST epoch seconds.
pub(super) fn ten() -> i64 {
    tickvault_storage::ltt_correction::date_ist_day(today()) * 86_400 + 36_000
}

/// Both legs at every strike: the call of the first strike is `first_id`, its
/// put `first_id + 1`, and so on.
pub(super) fn chain(
    class: &str,
    underlying: &str,
    expiry: u32,
    strikes: &[i64],
    first_id: u64,
) -> Vec<ContractRow> {
    (first_id..)
        .step_by(2)
        .zip(strikes)
        .flat_map(|(id, &s)| {
            [
                option(id, class, underlying, expiry, s, "CE"),
                option(id + 1, class, underlying, expiry, s, "PE"),
            ]
        })
        .collect()
}

pub(super) fn facts(rows: &[ContractRow]) -> ContractFactsDay {
    build_contract_facts(rows, today(), &calendar(), &[])
}

/// NSE option keys.
pub(super) fn watched(ids: &[u64]) -> Vec<ContractKey> {
    ids.iter().map(|id| (*id, 2)).collect()
}

/// A Full packet of a contract that traded at `at` (IST epoch seconds) and
/// arrived in the same second.
pub(super) fn packet(id: u64, at: i64, last: f32, day_volume: u32) -> ChainPacket {
    ChainPacket {
        security_id: id,
        received_ist_ns: at * NS,
        last,
        bid: last - 0.5,
        ask: last + 0.5,
        bid_qty: 130,
        ask_qty: 65,
        trade_ist_secs: u32::try_from(at).unwrap_or(0),
        day_volume,
        open_interest: 1_300,
        loss_seq: 0,
        last_qty: 65,
        segment: 2,
        kind: PacketKind::Full,
    }
}
