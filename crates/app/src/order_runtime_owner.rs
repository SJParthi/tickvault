//! The order runtime's half of the owner's trading buttons, on its 1 s
//! housekeeping tick (practice trading only).
//!
//! It is level-triggered, so a press survives a runtime respawn and nothing
//! can be lost in a queue: each tick reads the owner's state and
//!
//! - while stopped: halts the risk engine once per press (which sends the
//!   existing risk halt message unless trading was already halted; the press
//!   itself is the `owner_stop` audit row) and cancels open ENTRY orders;
//!   exits are left alone. A stop kept overnight halts again at the next
//!   start with a log line only: its message went out when it was pressed
//!   (noise lock §2.26 row 5);
//! - after a resume: ends that halt and no other;
//! - while a close-everything is pending: decides whether it ended. The
//!   exits themselves come from the live paper chain
//!   (`LiveFillChain::close_for_owner`), which owns the live prices; the
//!   chain is first told every position this book holds, so one restored
//!   after a restart is closed too;
//! - reports what it holds, so the button's answer is read back, never
//!   assumed.
//!
//! Switched off: one load.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tickvault_common::constants::{IST_UTC_OFFSET_NANOS, IST_UTC_OFFSET_SECONDS_I64};
use tickvault_common::error_code::ErrorCode;
use tickvault_common::order_types::TransactionType;
use tickvault_common::owner_control::{CloseOutcome, RuntimeHalt, RuntimeReport};
use tickvault_common::types::ExchangeSegment;
use tickvault_storage::order_audit_persistence::OrderAuditEvent;
use tickvault_storage::owner_action_audit::{OwnerActionNote, record_owner_action};
use tickvault_trading::oms::OrderManagementSystem;
use tickvault_trading::risk::engine::RiskEngine;
use tickvault_trading::risk::types::RiskBreach;
use tracing::{error, info, warn};

use super::{BookState, RuntimeCtx, reset_epoch_at};
use crate::live_fill::chain::PositionReport;

/// A close-everything still open after this long is reported.
const CLOSE_OVERDUE_SECS: i64 = 60;
/// Between two tries to save the owner's state after a failed write.
const SAVE_RETRY_SECS: u64 = 30;
const NANOS_PER_SEC: i64 = 1_000_000_000;

/// What the runtime remembers between ticks.
#[derive(Debug, Default)]
pub(super) struct OwnerSync {
    /// The first tick has run.
    started: bool,
    /// The press the risk engine was halted for.
    halted_for: Option<u64>,
    /// The press whose halt message went out and is still to be noted.
    told_stop: Option<u64>,
    /// The close the chain was told the held positions for.
    told_for: Option<i64>,
    /// The close whose overdue line was written.
    overdue_for: Option<i64>,
    last_save: Option<Instant>,
    /// Prevents stacking concurrent `spawn_blocking(retry_save)` tasks while a
    /// slow disk write is still in progress.
    save_in_flight: Arc<AtomicBool>,
}

impl OwnerSync {
    /// Clears the per-day halt latch after the 16:00 IST daily reset wipes
    /// `RiskEngine` so an active owner `Stop` immediately re-applies on Day 2.
    pub(crate) fn on_daily_reset(&mut self) {
        self.halted_for = None;
    }
}

/// How a pending close ended, `None` while it has not. `day_over`: the daily
/// reset passed since the press. `book_known`: the paper book was not lost
/// to an unreadable safety file, so an empty book really is flat. O(1).
fn close_outcome(
    day_over: bool,
    book_known: bool,
    open_positions: usize,
    open_entries: usize,
) -> Option<CloseOutcome> {
    if day_over {
        Some(CloseOutcome::ClearedByDailyReset)
    } else if book_known && open_positions == 0 && open_entries == 0 {
        Some(CloseOutcome::Flat)
    } else {
        None
    }
}

/// Why trading is halted, as the owner's resume needs to know it. O(1).
fn halt_of(risk: &RiskEngine, oms: &OrderManagementSystem) -> RuntimeHalt {
    if oms.is_order_halted() {
        return RuntimeHalt::Other;
    }
    match (risk.is_halted(), risk.halt_reason()) {
        (false, _) => RuntimeHalt::None,
        (true, Some(RiskBreach::ManualHalt)) => RuntimeHalt::Owner,
        (true, _) => RuntimeHalt::Other,
    }
}

/// Ids of the open orders that would open, grow, or flip a position.
///
/// An order only counts as a pure reduce if it is on the reducing side of a
/// non-zero net position AND its remaining lots fit inside the remaining
/// unallocated `|net_lots|` budget for `(security_id, exchange_segment)` (so
/// both an oversized single order like Sell 10 against +1 net lot AND excess
/// stacked opposite-side orders are cancelled on `Stop`). O(active orders log n).
fn open_entry_ids(oms: &OrderManagementSystem, risk: &RiskEngine) -> Vec<String> {
    let mut active: Vec<_> = oms.active_orders_iter().collect();
    active.sort_unstable_by(|a, b| {
        a.created_at_us
            .cmp(&b.created_at_us)
            .then_with(|| a.order_id.cmp(&b.order_id))
    });
    let mut reduce_budget: HashMap<(u64, ExchangeSegment), (i32, i64)> = HashMap::new();
    let mut cancel = Vec::new();
    for o in active {
        let key = (o.security_id, o.exchange_segment);
        let (net, budget) = *reduce_budget.entry(key).or_insert_with(|| {
            let n = risk.net_lots_for_in_segment(o.security_id, o.exchange_segment);
            (n, i64::from(n).abs())
        });
        let right_side = match o.transaction_type {
            TransactionType::Sell => net > 0,
            TransactionType::Buy => net < 0,
        };
        let remaining_qty = o.quantity.saturating_sub(o.traded_qty);
        let lot = i64::from(o.lot_size.max(1));
        let remaining_lots = if remaining_qty > 0 {
            (remaining_qty - 1) / lot + 1
        } else {
            0
        };
        let pure_reduce = right_side && remaining_lots > 0 && remaining_lots <= budget;
        if pure_reduce {
            if let Some(entry) = reduce_budget.get_mut(&key) {
                entry.1 = entry.1.saturating_sub(remaining_lots);
            }
        } else {
            cancel.push(o.order_id.clone());
        }
    }
    cancel
}

/// Tells the chain every open position of the paper book, so the
/// close-everything also reaches one the chain never sent (restored after a
/// restart). Uses the chain's own position-report channel, so it stays in
/// order with the reports of the orders in flight, and repeating it changes
/// nothing. `false` when a report found no room. O(positions tracked today),
/// once per close.
fn tell_chain_what_is_held(risk: &RiskEngine, ctx: &RuntimeCtx) -> bool {
    let Some(tx) = ctx.live_fill_positions.as_ref() else {
        return true;
    };
    let mut all = true;
    for (security_id, segment) in risk.open_position_keys() {
        let Some(p) = risk.position_in_segment(security_id, segment) else {
            continue;
        };
        if p.net_lots == 0 {
            continue;
        }
        let report = PositionReport {
            signal_id: None,
            security_id,
            segment: segment.binary_code(),
            expected_shares: 0,
            runtime_net_shares: i64::from(p.net_lots).saturating_mul(i64::from(p.lot_size.max(1))),
            runtime_before_shares: None,
            booked_avg_paise: None,
        };
        all &= tx.try_send(report).is_ok();
    }
    all
}

/// One tick (see the module doc). Cold: once a second.
pub(super) async fn drive_owner(
    sync: &mut OwnerSync,
    oms: &mut OrderManagementSystem,
    risk: &mut RiskEngine,
    book: &mut BookState,
    ctx: &RuntimeCtx,
    now_utc_secs: i64,
) {
    let owner = ctx.owner;
    if !owner.is_enabled() {
        return;
    }
    let seq = owner.seq();
    if owner.is_stopped() {
        if sync
            .told_stop
            .is_some_and(|told| owner.note_stop_told(told))
        {
            sync.told_stop = None;
            // Saved on this tick: the wait is for a write that failed.
            sync.last_save = None;
        }
        if sync.halted_for != Some(seq) || !risk.is_halted() {
            if owner.stop_told() || sync.told_stop == Some(seq) {
                risk.reapply_manual_halt();
            } else {
                risk.manual_halt();
                // Under a halt with another reason no message named the stop.
                sync.told_stop = risk.owner_stop_in_force().then_some(seq);
                if sync
                    .told_stop
                    .is_some_and(|told| owner.note_stop_told(told))
                {
                    sync.told_stop = None;
                    // Saved on this tick: the wait is for a write that failed.
                    sync.last_save = None;
                }
            }
            sync.halted_for = Some(seq);
        }
        for id in open_entry_ids(oms, risk) {
            // Tried again next tick if a rate or budget gate refuses it.
            if let Err(err) = oms.cancel_order(&id).await {
                warn!(?err, order_id = %id, "owner stop: an open paper entry was not cancelled yet");
            }
            book.sync_pending_paper_order(oms, &id, None);
        }
    } else {
        sync.told_stop = None;
        if (sync.halted_for.take().is_some() || (!sync.started && seq > 0))
            && risk.release_manual_halt()
        {
            // The first tick also covers a restart just after a resume, with the
            // owner's halt still in the safety file. A loss breach the stop was
            // covering halts again at once.
            risk.evaluate_daily_loss_halt();
        }
    }
    sync.started = true;

    let now_ist = now_utc_secs
        .saturating_add(IST_UTC_OFFSET_SECONDS_I64)
        .saturating_mul(NANOS_PER_SEC);
    if let Some(asked) = owner.close_pending() {
        if sync.told_for != Some(asked) && tell_chain_what_is_held(risk, ctx) {
            sync.told_for = Some(asked);
        }
        drive_close(sync, oms, risk, ctx, asked, now_utc_secs, now_ist);
    }

    let save_due = sync
        .last_save
        .is_none_or(|t| t.elapsed() >= Duration::from_secs(SAVE_RETRY_SECS));
    if owner.needs_save()
        && save_due
        && sync
            .save_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    {
        struct ClearInFlight(Arc<AtomicBool>);
        impl Drop for ClearInFlight {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        sync.last_save = Some(Instant::now());
        let guard = ClearInFlight(Arc::clone(&sync.save_in_flight));
        let _save = tokio::task::spawn_blocking(move || {
            let _guard = guard;
            if !owner.retry_save() {
                error!(
                    code = ErrorCode::OrderReady01GateRefused.code_str(),
                    source = "owner_control_not_saved",
                    "the owner's trading buttons: the state could not be saved; it holds in \
                     memory only and is tried again"
                );
            }
        });
    }

    owner.note_runtime(RuntimeReport {
        at_ist_ns: now_ist,
        seq,
        halt: halt_of(risk, oms),
        loss_limit_broken: risk.daily_loss_limit_broken(),
        open_positions: u32::try_from(risk.open_position_count()).unwrap_or(u32::MAX),
    });
}

/// The close-everything half of [`drive_owner`]: ends it when the book reads
/// flat or the day was reset, and reports it once when it is overdue.
fn drive_close(
    sync: &mut OwnerSync,
    oms: &OrderManagementSystem,
    risk: &RiskEngine,
    ctx: &RuntimeCtx,
    asked_ist_ns: i64,
    now_utc_secs: i64,
    now_ist_ns: i64,
) {
    let asked_utc_secs = asked_ist_ns
        .saturating_sub(IST_UTC_OFFSET_NANOS)
        .div_euclid(NANOS_PER_SEC);
    // Strict `>` (not `!=`) so a backward NTP clock step across a reset
    // boundary never falsely aborts an active `CloseAll` as `ClearedByDailyReset`.
    let day_over =
        reset_epoch_at(&ctx.calendar, now_utc_secs) > reset_epoch_at(&ctx.calendar, asked_utc_secs);
    let open = risk.open_position_count();
    let book_known = risk.halt_reason() != Some(RiskBreach::CorruptSafetyState);
    let ended = close_outcome(day_over, book_known, open, open_entry_ids(oms, risk).len());
    let Some(outcome) = ended else {
        let waited = now_ist_ns.saturating_sub(asked_ist_ns) / NANOS_PER_SEC;
        if waited >= CLOSE_OVERDUE_SECS && sync.overdue_for != Some(asked_ist_ns) {
            sync.overdue_for = Some(asked_ist_ns);
            error!(
                code = ErrorCode::OrderReady01GateRefused.code_str(),
                source = "owner_close_incomplete",
                open_positions = open,
                waited_secs = waited,
                "close everything: paper positions are still open; an instrument with no \
                 live price or no buyers, or with the paper chain off or the market \
                 closed, cannot be closed (practice only)"
            );
        }
        return;
    };
    if !ctx.owner.finish_close(asked_ist_ns, outcome, now_ist_ns) {
        return;
    }
    // Saved on this tick, not a while after the stop's own note.
    sync.last_save = None;
    info!(?outcome, open_positions = open, "close everything ended");
    let questdb = ctx.config.questdb.clone();
    let note = OwnerActionNote {
        at_ist_nanos: now_ist_ns,
        event: OrderAuditEvent::OwnerCloseEnded,
        request_id: format!("close-{asked_ist_ns}"),
        ok: outcome == CloseOutcome::Flat,
        detail: format!("outcome={outcome:?} open_positions={open}"),
    };
    // Never under this crate's tests: they have no database to write to.
    if !cfg!(test) {
        let _audit = tokio::spawn(async move { record_owner_action(&questdb, note).await });
    }
}

#[cfg(test)]
#[path = "order_runtime_owner_tests.rs"]
mod tests;

#[cfg(test)]
mod wave44_fix3_tests {
    use super::*;
    use secrecy::SecretString;
    use std::sync::atomic::AtomicUsize;
    use tickvault_common::owner_control::Action;
    use tickvault_trading::oms::{OmsError, OrderApiClient, OrderRateLimiter, TokenProvider};

    struct DummyToken;
    impl TokenProvider for DummyToken {
        fn get_access_token(&self) -> Result<SecretString, OmsError> {
            Ok(SecretString::from("paper"))
        }
    }

    #[derive(Clone, Default)]
    struct AlertCounter(Arc<AtomicUsize>);
    impl tickvault_trading::risk::engine::RiskAlertSink for AlertCounter {
        fn fire_risk_halt(&self, _reason: &'static str) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn test_wave44_fix3_pending_told_stop_never_fires_duplicate_alert_across_daily_reset() {
        let ctx = super::super::tests::make_ctx();
        let dir =
            std::env::temp_dir().join(format!("tv-wave44-fix3-told-stop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let now_utc = chrono::Utc::now().timestamp();
        let now_ist = (now_utc + IST_UTC_OFFSET_SECONDS_I64) * NANOS_PER_SEC;
        ctx.owner.load(&dir.join("s.json"), now_ist);

        let alerts = AlertCounter::default();
        let mut oms = OrderManagementSystem::new(
            OrderApiClient::new(
                reqwest::Client::new(),
                "http://127.0.0.1:9".to_owned(),
                "100".to_owned(),
            ),
            OrderRateLimiter::new(10),
            Box::new(DummyToken),
            "100".to_owned(),
        );
        let mut risk = RiskEngine::new(2.0, 100, 1_000_000.0);
        risk.set_alert_sink(Box::new(alerts.clone()));
        let mut book = BookState::new();
        let mut sync = OwnerSync::default();

        // Owner presses Stop -> seq = 1.
        assert!(ctx.owner.apply(&Action::Stop, "stop-1", now_ist).is_ok());
        let seq = ctx.owner.seq();
        assert!(!ctx.owner.stop_told());

        // Simulate Tick 1 having fired manual_halt() (alert #1) while
        // owner.note_stop_told(seq) returned WouldBlock, leaving
        // sync.told_stop = Some(seq) and owner.stop_told() == false.
        risk.manual_halt();
        assert_eq!(alerts.0.load(Ordering::SeqCst), 1);
        sync.halted_for = Some(seq);
        sync.told_stop = Some(seq);

        // 16:00 IST daily reset wipes RiskEngine and calls on_daily_reset().
        risk.reset_daily();
        sync.on_daily_reset();
        assert!(!risk.is_halted());
        assert!(!ctx.owner.stop_told());

        // Next drive_owner tick MUST flush told_stop first and call
        // reapply_manual_halt() (NO duplicate Critical Alert #2!).
        drive_owner(&mut sync, &mut oms, &mut risk, &mut book, &ctx, now_utc).await;
        assert!(risk.is_halted());
        assert!(risk.owner_stop_in_force());
        assert!(ctx.owner.stop_told());
        assert_eq!(sync.told_stop, None);
        assert_eq!(
            alerts.0.load(Ordering::SeqCst),
            1,
            "pending told_stop across daily reset must NOT fire duplicate alert"
        );

        // Resume clears stale sync.told_stop cleanly even if set beforehand.
        sync.told_stop = Some(seq);
        assert!(
            ctx.owner
                .apply(&Action::Resume { seq }, "res-1", now_ist)
                .is_ok()
        );
        drive_owner(&mut sync, &mut oms, &mut risk, &mut book, &ctx, now_utc).await;
        assert!(!risk.is_halted());
        assert_eq!(sync.told_stop, None);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
