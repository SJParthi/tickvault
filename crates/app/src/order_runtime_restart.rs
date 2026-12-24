//! The order runtime's side of a restart with a paper trade open: hands the
//! restored book to the paper chain and starts the check of it against
//! today's order rows ([`crate::restart_holding`]; only with `[live_fill]
//! restart_safe`), and writes a row for every open position the runtime is
//! about to forget (always; it only records). Cold: at a start and at the
//! daily reset.

use std::sync::Arc;

use tickvault_common::error_code::ErrorCode;
use tickvault_common::types::ExchangeSegment;
use tickvault_storage::live_order_events_persistence::LiveOrderEventKind;
use tickvault_trading::brutex_host::InstrumentKey;
use tickvault_trading::brutex_host::worst_fill::rupees_to_paise;
use tickvault_trading::risk::engine::RiskEngine;
use tickvault_trading::risk::types::PositionInfo;
use tickvault_trading::safety_state::SafetyLoadOutcome;
use tracing::warn;

use super::{RuntimeCtx, ist_day_number, reset_epoch_at};
use crate::restart_holding::{
    EntryGate, Handback, HeldPosition, RecordsJob, Verdict, bare_row, run_records_check, send_rows,
};

/// Positions named one by one in a log line's burst; the rows name them all.
const LOGGED_POSITIONS: usize = 20;

fn shares(p: &PositionInfo) -> i64 {
    i64::from(p.net_lots).saturating_mul(i64::from(p.lot_size.max(1)))
}

/// The open positions of the book. O(positions touched today).
pub(super) fn held_positions(risk: &RiskEngine) -> Vec<HeldPosition> {
    let mut held: Vec<HeldPosition> = risk
        .position_keys()
        .filter_map(|(security_id, segment)| {
            let p = risk.position_in_segment(security_id, segment)?;
            (p.net_lots != 0).then(|| HeldPosition {
                key: InstrumentKey {
                    security_id,
                    exchange_segment: segment.binary_code(),
                },
                net_shares: shares(p),
                avg_paise: rupees_to_paise(p.avg_entry_price).ok(),
            })
        })
        .collect();
    held.sort_by_key(|h| h.key);
    held
}

/// Hands the restored book to the chain and starts the check. Nothing without
/// a chain that runs with `restart_safe`.
pub(super) fn begin(
    ctx: &RuntimeCtx,
    risk: &RiskEngine,
    now_utc: i64,
    handback: Option<Arc<Handback>>,
) {
    let Some(handback) = handback else {
        return;
    };
    let held = held_positions(risk);
    if !held.is_empty() {
        warn!(
            code = ErrorCode::OrderReady01GateRefused.code_str(),
            source = "restart_with_open_trades",
            open = held.len(),
            "live paper fill: started with open paper trades; the chain is told what it holds \
             and entries wait until today's order rows agree (paper only)"
        );
    }
    let boot_ist_ns = crate::live_fill::wall_ist_ns();
    let run = handback.begin_run(held.clone());
    if reset_epoch_at(&ctx.calendar, now_utc) >= ist_day_number(now_utc) {
        // Past today's reset the book is empty by design while the day's rows
        // are not, and no candle is left to trade on: nothing to check.
        handback.publish(
            run,
            Verdict {
                gate: EntryGate::Open,
                trades: Vec::new(),
            },
        );
        return;
    }
    let q = &ctx.config.questdb;
    tokio::spawn(run_records_check(RecordsJob {
        handback,
        run,
        exec_url: format!("http://{}:{}/exec", q.host, q.http_port),
        events: ctx.live_fill_events.clone(),
        held,
        boot_ist_ns,
    }));
}

/// One open position about to be forgotten: what, how much, the entry and the
/// last price known.
type Forgotten = ((u64, ExchangeSegment), PositionInfo, Option<f64>);

fn write_forgotten(ctx: &RuntimeCtx, open: &[Forgotten], reason: &'static str) {
    if open.is_empty() {
        return;
    }
    let now = crate::live_fill::wall_ist_ns();
    for ((security_id, segment), p, _) in open.iter().take(LOGGED_POSITIONS) {
        warn!(
            code = ErrorCode::OrderReady01GateRefused.code_str(),
            source = "paper_position_forgotten",
            security_id,
            segment = segment.as_str(),
            shares = shares(p),
            avg_entry_price = p.avg_entry_price,
            reason,
            "an open paper position leaves the book without a closing trade"
        );
    }
    let rows = open.iter().zip(0i64..).map(|((key, p, mark), i)| {
        let mut row = bare_row(now, LiveOrderEventKind::Position, *key, shares(p));
        row.signal_id = now.saturating_add(i);
        row.avg_price_paise = rupees_to_paise(p.avg_entry_price).ok();
        row.ltp_paise = mark.and_then(|m| rupees_to_paise(m).ok());
        row.reason = Some(format!("{reason};open={}", open.len()));
        row
    });
    send_rows(ctx.live_fill_events.as_ref(), rows);
}

/// The open positions of the book with their last mark.
pub(super) fn open_with_marks(risk: &RiskEngine) -> Vec<Forgotten> {
    risk.position_keys()
        .filter_map(|(id, segment)| {
            let p = *risk.position_in_segment(id, segment)?;
            (p.net_lots != 0).then(|| ((id, segment), p, risk.last_mark_in_segment(id, segment)))
        })
        .collect()
}

/// Before the daily reset wipes the book: one row per position still open.
pub(super) fn note_open_at_reset(ctx: &RuntimeCtx, risk: &RiskEngine) {
    write_forgotten(ctx, &open_with_marks(risk), "open_at_daily_reset");
}

/// The open positions of a safety file from before the last daily reset: the
/// start does not restore them.
pub(super) fn not_carried(outcome: &SafetyLoadOutcome, current_epoch: i64) -> Vec<Forgotten> {
    match outcome {
        SafetyLoadOutcome::Loaded(s) if s.reset_epoch < current_epoch => s
            .risk
            .positions
            .iter()
            .filter(|p| p.info.net_lots != 0)
            .map(|p| ((p.security_id, p.exchange_segment), p.info, None))
            .collect(),
        _ => Vec::new(),
    }
}

/// One row per position [`not_carried`] over to this day.
pub(super) fn note_not_carried(ctx: &RuntimeCtx, outcome: &SafetyLoadOutcome, current_epoch: i64) {
    write_forgotten(
        ctx,
        &not_carried(outcome, current_epoch),
        "not_carried_to_this_day",
    );
}

#[cfg(test)]
#[path = "order_runtime_restart_tests.rs"]
mod tests;
