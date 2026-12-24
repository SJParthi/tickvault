//! Writes down when the paper risk engine stops trading and when the stop
//! ends: one `order_audit` row (`event = risk_halt`) each time, with the
//! reason and the profit or loss at that moment, and a local gauge that says
//! whether trading is stopped now and why.
//!
//! Looked at once a second on the runtime's housekeeping tick, so a row's
//! time is at most about a second late, and a stop that began and ended
//! between two looks is not written (its coded error line still is). Cold: a
//! compare when nothing changed. The row is written by a task of its own,
//! never on the runtime's loop.

use std::time::Duration;

use tickvault_common::config::QuestDbConfig;
use tickvault_common::error_code::ErrorCode;
use tickvault_storage::audit_spill::{AuditSpillTable, spawn_audit_spill_drain_once};
use tickvault_storage::order_audit_persistence::{
    OrderAuditRow, OrderAuditWriter, ensure_order_audit_table,
};
use tickvault_trading::risk::engine::RiskEngine;
use tickvault_trading::risk::types::RiskBreach;
use tracing::error;

use super::RuntimeCtx;
use crate::order_observability::{blocking_flush, risk_halt_change_row};

/// Gauge, one series per reason: 1 while trading is stopped for it (local
/// `/metrics` only).
const RISK_HALTED_GAUGE: &str = "tv_risk_halted";

/// The reasons a stop can carry, with their label.
const HALT_REASONS: [(RiskBreach, &str); 5] = [
    (RiskBreach::MaxDailyLossExceeded, "max_daily_loss"),
    (RiskBreach::PositionSizeLimitExceeded, "position_size"),
    (RiskBreach::ManualHalt, "manual"),
    (RiskBreach::PositionCapacityExhausted, "position_capacity"),
    (RiskBreach::CorruptSafetyState, "safety_file"),
];

/// Tries to have the table ready before a row is given up on.
const TABLE_READY_ATTEMPTS: u32 = 3;
/// Wait between two of those tries.
const TABLE_READY_RETRY_SECS: u64 = 20;

/// The last stop state seen.
#[derive(Debug)]
pub(super) struct HaltWatch {
    last: Option<RiskBreach>,
}

/// One change of the stop state.
#[derive(Debug, Clone, Copy, PartialEq)]
struct HaltChange {
    /// Stopped now (or stopped for another reason than before); `false` when
    /// the stop ended.
    halted: bool,
    reason: RiskBreach,
    realized_pnl: f64,
    open_pnl: f64,
}

impl HaltWatch {
    /// Publishes "not stopped" for every reason.
    pub(super) fn new() -> Self {
        publish(None);
        Self { last: None }
    }

    /// The change since the last look, or `None`. O(1).
    fn change(&mut self, risk: &RiskEngine) -> Option<HaltChange> {
        let now = risk
            .is_halted()
            .then(|| risk.halt_reason().unwrap_or(RiskBreach::ManualHalt));
        if now == self.last {
            return None;
        }
        let before = std::mem::replace(&mut self.last, now);
        publish(now);
        Some(HaltChange {
            halted: now.is_some(),
            reason: now.or(before)?,
            realized_pnl: risk.total_realized_pnl(),
            open_pnl: risk.total_unrealized_pnl(),
        })
    }

    /// Looks at the risk engine and writes a row for a change. A runtime with
    /// no safety file is a disk-isolated test and writes none.
    pub(super) fn observe(&mut self, risk: &RiskEngine, dry_run: bool, ctx: &RuntimeCtx) {
        let Some(c) = self.change(risk) else {
            return;
        };
        if ctx.safety_state_path.is_none() {
            return;
        }
        let row = change_row(&c, dry_run);
        tokio::spawn(write_row(ctx.config.questdb.clone(), row));
    }
}

fn publish(now: Option<RiskBreach>) {
    for (reason, label) in HALT_REASONS {
        let on = if now == Some(reason) { 1.0 } else { 0.0 };
        metrics::gauge!(RISK_HALTED_GAUGE, "reason" => label).set(on);
    }
}

fn change_row(c: &HaltChange, dry_run: bool) -> OrderAuditRow {
    risk_halt_change_row(
        &format!("{:?}", c.reason),
        c.halted,
        dry_run,
        c.realized_pnl,
        c.open_pnl,
    )
}

/// Appends and flushes one row once the table is ready (an ILP write never
/// creates it). A failed flush goes to the audit disk tier.
async fn write_row(questdb: QuestDbConfig, row: OrderAuditRow) {
    let mut ready = ensure_order_audit_table(&questdb).await;
    for _ in 1..TABLE_READY_ATTEMPTS {
        if ready {
            break;
        }
        tokio::time::sleep(Duration::from_secs(TABLE_READY_RETRY_SECS)).await;
        ready = ensure_order_audit_table(&questdb).await;
    }
    let written = if ready {
        spawn_audit_spill_drain_once(AuditSpillTable::OrderAudit, &questdb);
        let mut writer = OrderAuditWriter::new(&questdb);
        writer
            .append_order_audit_row(&row)
            .and_then(|()| blocking_flush(|| writer.flush()))
            .map_err(|err| format!("{err:#}"))
    } else {
        Err("the order_audit table is not ready".to_owned())
    };
    if let Err(err) = written {
        error!(
            code = ErrorCode::Audit06OrderWriteFailed.code_str(),
            stage = "risk_halt_row",
            detail = %row.detail,
            %err,
            "AUDIT-06: the order_audit row of a trading stop (or its end) was not written"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tickvault_common::types::ExchangeSegment;

    #[test]
    fn test_change_reports_each_stop_and_each_end_once() {
        let mut risk = RiskEngine::new(2.0, 100, 1_000_000.0);
        let mut w = HaltWatch::new();
        assert_eq!(w.change(&risk), None);
        let seg = ExchangeSegment::NseFno;
        risk.record_fill_in_segment(7, seg, 10, 200.0, 75);
        risk.update_market_price_in_segment(7, seg, 150.0);
        assert!(risk.evaluate_daily_loss_halt());
        let c = w.change(&risk).expect("the stop");
        assert!(c.halted);
        assert_eq!(c.reason, RiskBreach::MaxDailyLossExceeded);
        assert!((c.open_pnl + 37_500.0).abs() < 1e-6, "{c:?}");
        assert_eq!(w.change(&risk), None, "written once");
        // Another reason while stopped is a new row.
        risk.force_halt_corrupt_state();
        assert_eq!(
            w.change(&risk).map(|c| (c.halted, c.reason)),
            Some((true, RiskBreach::CorruptSafetyState))
        );
        risk.reset_halt();
        assert_eq!(
            w.change(&risk).map(|c| (c.halted, c.reason)),
            Some((false, RiskBreach::CorruptSafetyState))
        );
        assert_eq!(w.change(&risk), None);
    }

    #[test]
    fn test_risk_halt_change_row_says_stopped_or_ended_with_the_profit() {
        let mut c = HaltChange {
            halted: true,
            reason: RiskBreach::MaxDailyLossExceeded,
            realized_pnl: -100.0,
            open_pnl: -20.5,
        };
        let row = change_row(&c, true);
        assert_eq!(row.event.as_str(), "risk_halt");
        assert_eq!((row.order_status, row.outcome), ("halted", "halted"));
        assert_eq!(row.mode, "paper");
        assert_eq!(
            row.detail,
            "daily loss limit hit (risk_breach=MaxDailyLossExceeded), \
             realized_pnl=-100.00, open_pnl=-20.50"
        );
        c.halted = false;
        let row = change_row(&c, true);
        assert_eq!((row.order_status, row.outcome), ("running", "ended"));
    }
}
