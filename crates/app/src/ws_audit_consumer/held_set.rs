//! One `ws_event_audit` row per contract that arrives on, or leaves, a
//! market-data socket (2026-12-24), so "was this contract blind at 10:02?"
//! joins to `feed_gap_audit` on `(ws_type, connection_index)`.
//!
//! The socket hands over its whole set after every confirmed change; this
//! task keeps the last set per socket and writes only the difference, so a
//! reconnect that replays the same set writes nothing. About one row per
//! subscribed contract a day (22,000 or so), on a writer of its own: a burst
//! waits here and never pushes a socket's connect or disconnect row out of
//! the lifecycle channel.
//!
//! Honest limits: a process stop writes no "left" rows (the stop itself is
//! the end of every line), and a restart writes each contract's row again.

use std::collections::HashSet;

use tickvault_common::ws_event_types::{
    WsAuditInstrument, WsEventAuditRow, WsEventKind, WsSubscriptionDetail,
};
use tickvault_core::websocket::held_set_audit::{HeldSetEvent, install_held_set_audit};
use tickvault_core::websocket::pool_supervisor::WsSubscriptionAuditEvent;
use tokio::sync::mpsc;
use tracing::error;

use super::{GAP_SLOTS, StrictStamp, now_ist_nanos, subscription_row};

/// Leaves the per-contract rows out of a `ws_event_audit` read that wants
/// connection events only: they outnumber those a thousand to one.
pub(crate) const NOT_A_CONTRACT_ROW_SQL: &str =
    "event_kind not in ('contract_subscribed', 'contract_unsubscribed')";

/// Reason slug on every per-contract row.
const HELD_SET_REASON: &str = "held_set";

/// Held-set changes waiting for this task: one per socket change, so this is
/// two changes on each of the 32 slots.
const HELD_SET_CHANNEL_CAPACITY: usize = GAP_SLOTS * 2;

/// Installs the process's held-set channel and spawns its consumer. A second
/// call in one process does nothing: the first consumer already has it.
pub(super) fn spawn_held_set_audit(questdb_cfg: &tickvault_common::config::QuestDbConfig) {
    let (tx, rx) = mpsc::channel(HELD_SET_CHANNEL_CAPACITY);
    if !install_held_set_audit(tx) {
        return;
    }
    let cfg = questdb_cfg.clone();
    tokio::spawn(run_held_set_audit(rx, move || {
        super::spawn_ws_event_audit_consumer(cfg.clone())
    }));
}

/// Writes each change's rows, waiting for the writer when it is behind. The
/// writer is opened at the first row.
async fn run_held_set_audit(
    mut rx: mpsc::Receiver<HeldSetEvent>,
    open_writer: impl Fn() -> mpsc::Sender<WsEventAuditRow> + Send,
) {
    let mut writer: Option<mpsc::Sender<WsEventAuditRow>> = None;
    let mut held = HeldSets::new();
    let mut stamp = StrictStamp::new();
    while let Some(event) = rx.recv().await {
        let age = i64::try_from(event.at.elapsed().as_nanos()).unwrap_or(i64::MAX);
        let at = now_ist_nanos().saturating_sub(age);
        for change in held.changes(&event) {
            let row = subscription_row(change, stamp.next(at));
            let tx = writer.get_or_insert_with(&open_writer);
            if tx.send(row).await.is_err() {
                error!(
                    code = tickvault_common::error_code::ErrorCode::AuditWs01EventWriteFailed
                        .code_str(),
                    source = "held_set_audit_writer_gone",
                    "ws_event_audit: the per-contract row writer has stopped; which contract \
                     is on which socket is no longer recorded by this process"
                );
                return;
            }
        }
    }
}

/// The last known set of every socket, by global connection index.
struct HeldSets {
    slots: Vec<HashSet<WsAuditInstrument>>,
}

impl HeldSets {
    fn new() -> Self {
        Self {
            slots: (0..GAP_SLOTS).map(|_| HashSet::new()).collect(),
        }
    }

    /// What changed on the event's socket since its previous event: leavers,
    /// then arrivals. O(held), once per change. An index past the slots is
    /// ignored (the supervisor never issues one).
    fn changes(&mut self, event: &HeldSetEvent) -> Vec<WsSubscriptionAuditEvent> {
        let Some(slot) = self.slots.get_mut(usize::from(event.connection_index)) else {
            return Vec::new();
        };
        let now: HashSet<WsAuditInstrument> = event
            .instruments
            .iter()
            .map(|i| WsAuditInstrument {
                security_id: i.security_id,
                segment: i.segment,
            })
            .collect();
        let held = u32::try_from(now.len()).unwrap_or(u32::MAX);
        let row = |kind, instrument, new_instrument| WsSubscriptionAuditEvent {
            endpoint: event.endpoint,
            connection_index: event.connection_index,
            kind,
            reason: HELD_SET_REASON,
            dhan_code: None,
            detail: WsSubscriptionDetail {
                instrument,
                new_instrument,
                held: Some(held),
                ..WsSubscriptionDetail::NONE
            },
        };
        let mut out: Vec<WsSubscriptionAuditEvent> = slot
            .difference(&now)
            .map(|gone| row(WsEventKind::ContractUnsubscribed, Some(*gone), None))
            .collect();
        out.extend(
            now.difference(slot)
                .map(|new| row(WsEventKind::ContractSubscribed, None, Some(*new))),
        );
        *slot = now;
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tickvault_common::types::ExchangeSegment;
    use tickvault_core::websocket::pool_budget::DhanEndpointType;
    use tickvault_core::websocket::pool_supervisor::SubscribeInstrument;

    fn event(connection_index: u8, set: &[(u64, ExchangeSegment)]) -> HeldSetEvent {
        HeldSetEvent {
            endpoint: DhanEndpointType::MainFeed,
            connection_index,
            at: std::time::Instant::now(),
            instruments: set
                .iter()
                .map(|&(security_id, segment)| SubscribeInstrument {
                    security_id,
                    segment,
                })
                .collect(),
        }
    }

    #[test]
    fn test_changes_writes_arrivals_and_leavers_and_nothing_on_a_replayed_set() {
        use ExchangeSegment::{IdxI, NseEquity};
        let mut held = HeldSets::new();
        // I-P1-11: id 27 in two segments is two contracts.
        let first = held.changes(&event(2, &[(27, IdxI), (27, NseEquity)]));
        assert_eq!(first.len(), 2);
        assert!(first.iter().all(|c| {
            c.kind == WsEventKind::ContractSubscribed
                && c.detail.new_instrument.is_some()
                && c.detail.held == Some(2)
        }));
        assert!(
            held.changes(&event(2, &[(27, NseEquity), (27, IdxI)]))
                .is_empty(),
            "a reconnect replays the same set: no row"
        );
        let moved = held.changes(&event(2, &[(27, IdxI), (30, IdxI)]));
        assert_eq!(moved.len(), 2);
        assert_eq!(moved[0].kind, WsEventKind::ContractUnsubscribed);
        assert_eq!(
            moved[0].detail.instrument,
            Some(WsAuditInstrument {
                security_id: 27,
                segment: NseEquity
            })
        );
        assert_eq!(moved[1].kind, WsEventKind::ContractSubscribed);
        // Another socket has its own set.
        assert_eq!(held.changes(&event(3, &[(27, IdxI)])).len(), 1);
        assert!(held.changes(&event(u8::MAX, &[(1, IdxI)])).is_empty());
    }

    /// Every row reaches the writer even when it is far behind (a 1-slot
    /// channel here), each with its own strictly later stamp, and the writer
    /// is not opened until there is a row.
    #[tokio::test]
    async fn test_regression_run_held_set_audit_writes_one_row_per_contract() {
        let (tx, rx) = mpsc::channel(4);
        let (row_tx, mut row_rx) = mpsc::channel(1);
        let task = tokio::spawn(run_held_set_audit(rx, move || row_tx.clone()));
        let set: Vec<(u64, ExchangeSegment)> =
            (1..=300).map(|id| (id, ExchangeSegment::NseFno)).collect();
        tx.send(event(1, &[])).await.expect("open");
        tx.send(event(1, &set)).await.expect("open");
        drop(tx);
        let mut rows = Vec::new();
        while let Some(row) = row_rx.recv().await {
            rows.push(row);
        }
        task.await.expect("the task ends with its channel");
        assert_eq!(rows.len(), 300);
        // `ts` is stored in whole microseconds, so two rows one nanosecond
        // apart would be one row after DEDUP.
        assert!(
            rows.windows(2)
                .all(|w| w[0].event_ts_ist_nanos / 1_000 < w[1].event_ts_ist_nanos / 1_000),
            "no two rows may share a stored DEDUP key"
        );
        let ids: HashSet<WsAuditInstrument> = rows
            .iter()
            .filter_map(|r| r.subscription.new_instrument)
            .collect();
        assert_eq!(ids.len(), 300);
        assert!(rows.iter().all(|r| r.connection_index == 1));
    }

    #[test]
    fn test_not_a_contract_row_sql_names_both_kinds() {
        for kind in [
            WsEventKind::ContractSubscribed,
            WsEventKind::ContractUnsubscribed,
        ] {
            assert!(NOT_A_CONTRACT_ROW_SQL.contains(&format!("'{}'", kind.as_str())));
        }
    }
}
