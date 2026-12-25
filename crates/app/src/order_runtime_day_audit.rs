//! What the paper order runtime writes down that no other table keeps:
//!
//! - one `pnl_audit` row (`on_eod`) at the daily reset, before the book is
//!   cleared: booked profit, open profit and how many positions were open;
//! - one `order_audit` row for each self-test order it places and each order
//!   it fills from a mark (the live paper chain's own orders are in
//!   `live_order_events`);
//! - one `order_audit` row (`position_cleared`) for each open position a
//!   reset clears while that chain is off.
//!
//! Cold: once a day and once a paper fill, never per tick. Each row is written
//! by a task of its own, to the database or to the audit disk tier while it is
//! down, and never holds the runtime's loop. A runtime with no safety file is
//! a disk-isolated test and writes nothing.
//!
//! Honest limits: a day whose reset the app was off for gets no P&L row (its
//! open positions are still written down at the next start), and a self-test
//! order cancelled at its time-out keeps only its `placed` row.

use tickvault_common::config::QuestDbConfig;
use tickvault_common::error_code::ErrorCode;
use tickvault_common::segment::segment_code_to_str;
use tickvault_common::trading_calendar::TradingCalendar;
use tickvault_common::types::ExchangeSegment;
use tickvault_storage::order_audit_persistence::{OrderAuditEvent, OrderAuditRow};
use tickvault_storage::owner_action_audit::record_order_audit_rows;
use tickvault_storage::pnl_audit_persistence::{
    PNL_AUDIT_AGGREGATE_SECURITY_ID, PNL_AUDIT_AGGREGATE_SEGMENT, PnlAuditRow, PnlSnapshotKind,
    ensure_pnl_audit_table,
};
use tickvault_storage::pnl_day_record::record_pnl_audit_row;
use tickvault_trading::oms::{FillEvent, ManagedOrder, OrderManagementSystem};
use tickvault_trading::risk::engine::RiskEngine;
use tickvault_trading::risk::types::PositionInfo;
use tracing::error;

use super::RuntimeCtx;
use super::book_watch::cleared_reason;
use crate::order_observability::{base_row, ist_midnight_nanos};

const FEED: &str = "dhan";

/// What one writing task takes.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Record {
    Orders(Vec<OrderAuditRow>),
    DayPnl(PnlAuditRow),
}

/// Makes sure `pnl_audit` is there with its key, on a task of its own; a
/// refusal starts the shared background re-run. Once per runtime start.
pub(super) fn ensure_table_at_start(ctx: &RuntimeCtx) {
    if ctx.safety_state_path.is_none() {
        return;
    }
    let questdb = ctx.config.questdb.clone();
    tokio::spawn(async move {
        if !ensure_pnl_audit_table(&questdb).await {
            crate::candle_ddl_boot::spawn_audit_ensure_until_keyed_once(&questdb);
        }
    });
}

/// Writes the day's profit down. Call it before the book is cleared. A day
/// with no session, no profit and nothing open writes no row.
pub(super) fn note_day_end(ctx: &RuntimeCtx, risk: &RiskEngine, dry_run: bool) {
    let row = closing_row(risk, dry_run, crate::live_fill::wall_ist_ns());
    if day_row_due(&ctx.calendar, &row) {
        send(ctx, Record::DayPnl(row));
    }
}

/// IST midnight of the day a reset at `now_ist_ns` closes. A reset runs at
/// 16:00 or later, or just after midnight for the day before, so it is the
/// date 12 hours earlier. A process that wakes after noon the next day still
/// dates its row that day.
fn closed_day_ist_nanos(now_ist_ns: i64) -> i64 {
    const HALF_DAY_NANOS: i64 = 43_200 * 1_000_000_000;
    ist_midnight_nanos(now_ist_ns.saturating_sub(HALF_DAY_NANOS))
}

fn closing_row(risk: &RiskEngine, dry_run: bool, now_ist_ns: i64) -> PnlAuditRow {
    PnlAuditRow {
        trading_date_ist_nanos: closed_day_ist_nanos(now_ist_ns),
        ..day_row(risk, dry_run, now_ist_ns)
    }
}

fn day_row(risk: &RiskEngine, dry_run: bool, now_ist_ns: i64) -> PnlAuditRow {
    PnlAuditRow {
        ts_ist_nanos: now_ist_ns,
        trading_date_ist_nanos: ist_midnight_nanos(now_ist_ns),
        security_id: PNL_AUDIT_AGGREGATE_SECURITY_ID,
        exchange_segment: PNL_AUDIT_AGGREGATE_SEGMENT,
        snapshot_kind: PnlSnapshotKind::OnEod,
        net_position_qty: 0,
        avg_entry_price: 0.0,
        mark_price: 0.0,
        realized_pnl: risk.total_realized_pnl(),
        unrealized_pnl: risk.total_unrealized_pnl(),
        mode: if dry_run { "paper" } else { "live" },
        feed: FEED,
        open_positions: Some(i64::try_from(risk.open_position_count()).unwrap_or(i64::MAX)),
    }
}

/// A weekend or holiday process must not leave an empty trading-day row.
fn day_row_due(calendar: &TradingCalendar, row: &PnlAuditRow) -> bool {
    let empty =
        row.realized_pnl == 0.0 && row.unrealized_pnl == 0.0 && row.open_positions == Some(0);
    let day = chrono::DateTime::from_timestamp_nanos(row.trading_date_ist_nanos).date_naive();
    !empty || calendar.is_session_day(day)
}

/// The row of a paper order the runtime itself just placed.
pub(super) fn note_placed(ctx: &RuntimeCtx, oms: &OrderManagementSystem, order_id: &str) {
    if let Some(order) = oms.order(order_id) {
        send_orders(ctx, vec![order_row(order, oms.is_dry_run())]);
    }
}

/// The row of a paper order the runtime just filled from a mark.
pub(super) fn note_filled(ctx: &RuntimeCtx, dry_run: bool, order: &ManagedOrder, fill: &FillEvent) {
    let lot_size = i64::from(fill.lot_size.max(1));
    let row = OrderAuditRow {
        event: OrderAuditEvent::Filled,
        quantity: i64::from(fill.fill_lots.unsigned_abs()).saturating_mul(lot_size),
        price: fill.avg_price,
        order_status: "traded",
        detail: "filled at the mark price".to_owned(),
        ..order_row(order, dry_run)
    };
    send_orders(ctx, vec![row]);
}

/// The `placed` row of an order.
fn order_row(order: &ManagedOrder, dry_run: bool) -> OrderAuditRow {
    OrderAuditRow {
        order_id: order.order_id.clone(),
        correlation_id: order.correlation_id.clone(),
        security_id: i64::try_from(order.security_id).unwrap_or(-1),
        exchange_segment: segment_code_to_str(order.exchange_segment.binary_code()),
        transaction_type: order.transaction_type.as_str(),
        quantity: order.quantity,
        price: order.price,
        order_status: "pending",
        ..base_row(dry_run, FEED)
    }
}

/// The `position_cleared` row of a position a daily reset wipes: the side and
/// quantity that would have closed it, and its last price (0 when never
/// priced). The book is a paper one. Its `order_id` names the position, or two
/// rows of one instant would share a key and keep only one.
pub(super) fn cleared_row(
    (security_id, segment): (u64, ExchangeSegment),
    pos: &PositionInfo,
    mark: Option<f64>,
) -> OrderAuditRow {
    let segment = segment_code_to_str(segment.binary_code());
    let lots = i64::from(pos.net_lots.unsigned_abs());
    OrderAuditRow {
        order_id: format!("position-{security_id}-{segment}"),
        event: OrderAuditEvent::PositionCleared,
        security_id: i64::try_from(security_id).unwrap_or(-1),
        exchange_segment: segment,
        transaction_type: if pos.net_lots > 0 { "SELL" } else { "BUY" },
        quantity: lots.saturating_mul(i64::from(pos.lot_size.max(1))),
        price: mark.unwrap_or(0.0),
        order_status: "not_sold",
        outcome: "cleared",
        detail: format!(
            "{};avg_entry={:.2}",
            cleared_reason(pos, mark),
            pos.avg_entry_price
        ),
        ..base_row(true, FEED)
    }
}

/// Writes the rows, if any.
pub(super) fn send_orders(ctx: &RuntimeCtx, rows: Vec<OrderAuditRow>) {
    if !rows.is_empty() {
        send(ctx, Record::Orders(rows));
    }
}

fn send(ctx: &RuntimeCtx, record: Record) {
    #[cfg(test)]
    tests::note_sent(&record);
    if ctx.safety_state_path.is_none() {
        return;
    }
    tokio::spawn(write(ctx.config.questdb.clone(), record));
}

/// A row neither the database nor the disk took is logged in full.
async fn write(questdb: QuestDbConfig, record: Record) {
    match record {
        Record::Orders(rows) => {
            let text = format!("{rows:?}");
            if let Err(err) = record_order_audit_rows(&questdb, rows).await {
                error!(
                    code = ErrorCode::Audit06OrderWriteFailed.code_str(),
                    stage = "order_runtime_rows",
                    rows = %text,
                    %err,
                    "AUDIT-06: order_audit rows of the paper order runtime were not written"
                );
            }
        }
        Record::DayPnl(row) => {
            let text = format!("{row:?}");
            if let Err(err) = record_pnl_audit_row(&questdb, row).await {
                error!(
                    code = ErrorCode::StorageGap03AuditWriteFailed.code_str(),
                    stage = "order_runtime_day_pnl",
                    row = %text,
                    %err,
                    "STORAGE-GAP-03: the day's pnl_audit row of the paper order runtime was \
                     not written"
                );
            }
        }
    }
}

#[cfg(test)]
#[path = "order_runtime_day_audit_tests.rs"]
mod tests;
