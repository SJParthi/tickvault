//! Is each instrument's data good enough to trade on? (2026-12-24)
//!
//! Three parts, none on the price path:
//!
//! 1. **Every evening, one mark per instrument** ([`evening`]): `OK`,
//!    `USABLE`, `BAD` or `UNKNOWN` in `contract_quality_daily`, and every
//!    blind stretch in `contract_holes`. It is worked out from which socket the
//!    instrument was on ([`live`] keeps that record, [`socket_log`] is its
//!    file), when that socket or the app was down, and the stored candles
//!    ([`grade`]).
//! 2. **While the market is open** ([`live`]): are the strategy's own
//!    instruments arriving ([`needs`]), and has one gone quiet ([`quiet`])?
//!    Log lines only.
//! 3. **The paper-entry gate** ([`gate`]), off by default: no NEW entry in an
//!    instrument that is not arriving or whose last session was `BAD`. An exit
//!    is never asked.
//!
//! No strategy runs in this app yet and `[live_fill]` is off, so parts 2 and 3
//! have nothing to do today.

pub mod evening;
pub mod gate;
pub mod grade;
pub mod live;
pub mod needs;
pub mod quiet;
pub mod report;
pub mod socket_log;
pub mod spans;

use std::sync::Arc;

use tickvault_common::config::ApplicationConfig;
use tickvault_common::trading_calendar::TradingCalendar;
use tracing::info;

/// The I-P1-11 identity: `(security_id, wire segment byte)`.
pub type ContractKey = (u64, u8);

/// The IST second of the day of an IST epoch nanosecond.
#[must_use]
pub fn secs_of_day(ist_ns: i64) -> u32 {
    let secs = ist_ns.div_euclid(1_000_000_000).rem_euclid(86_400);
    u32::try_from(secs).unwrap_or(0)
}

/// Starts the two tasks and sets the gate, once, at boot. With the report and
/// the gate both off it starts nothing.
// TEST-EXEMPT: spawns the two loops over live I/O; their steps are tested in `live` and `evening`.
pub fn spawn_contract_quality(config: &Arc<ApplicationConfig>, calendar: &Arc<TradingCalendar>) {
    let settings = config.contract_quality.clone();
    gate::register_gate_metrics();
    let gate = gate::default_gate();
    gate.configure(settings.gate_enabled, settings.gate_blocks_unknown);
    if !settings.report_enabled && !settings.gate_enabled {
        return;
    }
    info!(
        report = settings.report_enabled,
        gate = settings.gate_enabled,
        gate_blocks_unknown = settings.gate_blocks_unknown,
        min_needed_live_pct = settings.min_needed_live_pct,
        "contract quality: started"
    );
    evening::register_unsaved_rows();
    tokio::spawn(live::run_live_poll(settings, gate));
    tokio::spawn(evening::run_evening(
        Arc::clone(config),
        Arc::clone(calendar),
        gate,
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_secs_of_day_wraps_at_ist_midnight() {
        assert_eq!(secs_of_day(0), 0);
        assert_eq!(secs_of_day(86_399 * 1_000_000_000 + 999_999_999), 86_399);
        assert_eq!(secs_of_day(86_400 * 1_000_000_000), 0);
        assert_eq!(secs_of_day(-1), 86_399);
    }
}
