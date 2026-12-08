//! Extracted from `pool_supervisor.rs` (Wave-19B) to keep `pool_supervisor.rs`
//! under its source-size ratchet ceiling while preserving every audit test.

use super::*;
use tickvault_common::ws_event_types::{WsAuditInstrument, WsEventKind};

fn slot(endpoint: DhanEndpointType, global_index: u8) -> ConnectionSlot {
    ConnectionSlot {
        account: crate::websocket::pool_budget::DhanAccount::Primary,
        endpoint,
        pool_index: 0,
        global_index,
    }
}

fn inst(security_id: SecurityId, segment: ExchangeSegment) -> SubscribeInstrument {
    SubscribeInstrument {
        security_id,
        segment,
    }
}

fn production() -> &'static str {
    let src = include_str!("../pool_supervisor.rs");
    src.split("#[cfg(test)]").next().unwrap_or(src)
}

#[test]
fn the_emit_try_sends_and_counts_a_drop_instead_of_blocking() {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<WsSubscriptionAuditEvent>(1);
    let event = overflow_park_audit_event(slot(DhanEndpointType::Depth200, 12), Some(805), 1);
    assert!(try_emit_subscription_audit(&tx, event));
    // Full: refused at once, never awaited.
    assert!(!try_emit_subscription_audit(&tx, event));
    assert_eq!(rx.try_recv().ok(), Some(event));
    drop(rx);
    // Closed: also refused, also counted, never a panic.
    assert!(!try_emit_subscription_audit(&tx, event));
}

#[test]
fn a_swap_row_names_both_instruments_by_composite_key_and_its_outcome() {
    let old = inst(52_175, ExchangeSegment::NseFno);
    let new = inst(52_176, ExchangeSegment::NseFno);
    let audit = SwapAudit::new(slot(DhanEndpointType::Depth200, 12), old, new);
    let held = audit.event(&SwapOutcome::Held, 1);
    assert_eq!(held.kind, WsEventKind::SubscriptionSwapped);
    assert_eq!(held.connection_index, 12);
    assert_eq!(held.endpoint, DhanEndpointType::Depth200);
    assert_eq!(held.reason, "applied");
    assert_eq!(
        held.detail.instrument,
        Some(WsAuditInstrument {
            security_id: 52_175,
            segment: ExchangeSegment::NseFno
        })
    );
    assert_eq!(
        held.detail.new_instrument,
        Some(WsAuditInstrument {
            security_id: 52_176,
            segment: ExchangeSegment::NseFno
        })
    );
    assert_eq!(
        (held.detail.added, held.detail.removed, held.detail.held),
        (Some(1), Some(1), Some(1))
    );
    let refused = audit.event(
        &SwapOutcome::NotHeld {
            reason: SwapOutcome::REASON_REFUSED,
        },
        1,
    );
    assert_eq!(refused.reason, "refused");
    assert_eq!(
        (refused.detail.added, refused.detail.removed),
        (Some(0), Some(0))
    );
    let emptied = audit.event(
        &SwapOutcome::NotHeld {
            reason: SwapOutcome::REASON_EMPTIED,
        },
        1,
    );
    assert_eq!(emptied.reason, "emptied");
    assert_eq!(
        (emptied.detail.added, emptied.detail.removed),
        (Some(0), Some(1))
    );
}

#[test]
fn a_resubscribe_row_carries_counts_and_names_only_a_single_instrument() {
    let a = inst(1, ExchangeSegment::NseFno);
    let b = inst(1, ExchangeSegment::NseEquity);
    let c = inst(3, ExchangeSegment::NseFno);
    let s = slot(DhanEndpointType::MainFeed, 2);
    let multi = ResubscribeAudit::new(s, &[a, b], &[c]).event("applied", 1, 2, 4_000);
    assert_eq!(multi.kind, WsEventKind::SubscriptionResubscribed);
    assert_eq!(multi.detail.instrument, None, "two left: counts only");
    assert_eq!(
        multi.detail.new_instrument,
        Some(WsAuditInstrument {
            security_id: 3,
            segment: ExchangeSegment::NseFno
        })
    );
    assert_eq!(
        (multi.detail.added, multi.detail.removed, multi.detail.held),
        (Some(1), Some(2), Some(4_000))
    );
    let single = ResubscribeAudit::new(s, &[b], &[]).event("refused", 0, 0, 10);
    // Same id, other segment: the row keeps the segment (I-P1-11).
    assert_eq!(
        single.detail.instrument,
        Some(WsAuditInstrument {
            security_id: 1,
            segment: ExchangeSegment::NseEquity
        })
    );
    assert_eq!(single.detail.new_instrument, None);
    let huge = ResubscribeAudit::new(s, &[], &[]).event("applied", usize::MAX, 0, 0);
    assert_eq!(huge.detail.added, Some(u32::MAX), "saturates, never wraps");
}

#[test]
fn a_ghost_row_and_an_overflow_park_row() {
    let ghost = inst(52_175, ExchangeSegment::NseFno);
    let s = slot(DhanEndpointType::Depth20, 7);
    let sent = ghost_resend_audit_event(s, ghost, "sent", 49);
    assert_eq!(sent.kind, WsEventKind::GhostUnsubscribeResent);
    assert_eq!(sent.reason, "sent");
    assert_eq!(sent.detail.removed, Some(1));
    assert_eq!(sent.detail.held, Some(49));
    assert_eq!(
        sent.detail.instrument.map(|i| (i.security_id, i.segment)),
        Some((52_175, ExchangeSegment::NseFno))
    );
    let held_again = ghost_resend_audit_event(s, ghost, "held_again", 50);
    assert_eq!(held_again.detail.removed, Some(0));
    let park = overflow_park_audit_event(s, Some(805), 50);
    assert_eq!(park.kind, WsEventKind::OverflowParked);
    assert_eq!(park.reason, ParkReason::PoolOverflow.as_str());
    assert_eq!(park.dhan_code, Some(805));
    assert_eq!(park.detail.held, Some(50));
    assert_eq!(park.detail.instrument, None);
}

/// Every swap exit except the no-op passes its audit to `answer_swap`,
/// and the 805-breaker exit emits its own row.
#[test]
fn every_swap_exit_writes_an_audit_row() {
    let prod = production();
    let arm = prod
        .find("Ok(LiveSubscriptionCommand::Swap { old, new, ack }) => {")
        .expect("the swap arm");
    let end = prod[arm..]
        .find("Ok(LiveSubscriptionCommand::ProbeUnsubscribe {")
        .expect("the next arm");
    let body = &prod[arm..arm + end];
    assert!(body.contains("let swap_audit = SwapAudit::new(supervisor.slot(), old, new);"));
    let calls = body.matches("answer_swap(").count();
    let audited = body
        .matches("Some((swap_audit, guard_len_u32(guard))),")
        .count();
    let unaudited = body
        .matches("answer_swap(ack, SwapOutcome::Held, None);")
        .count()
        + body.matches("answer_swap(ack, outcome, None);").count();
    assert_eq!(unaudited, 2, "only the no-op and the 805 exit pass None");
    assert_eq!(
        audited + unaudited,
        calls,
        "an answer_swap with no audit row"
    );
    assert!(body.contains("refused.reason = ResubscribeOutcome::REASON_HALTED_805;"));
    assert!(body.contains("emit_subscription_audit(refused);"));
}

/// Every resubscribe exit except the no-op writes an audit row.
#[test]
fn every_resubscribe_exit_writes_an_audit_row() {
    let prod = production();
    let start = prod
        .find("async fn apply_resubscribe")
        .expect("apply_resubscribe");
    let end = prod[start..]
        .find("\n/// Why a supervised connection loop returned.")
        .expect("end of apply_resubscribe");
    let body = &prod[start..start + end];
    assert!(body.contains(
        "let audit = ResubscribeAudit::new(supervisor.slot(), &unsubscribe, &subscribe);"
    ));
    let answers = body.matches("answer_resubscribe(").count();
    let emits = body.matches("audit.emit(").count();
    assert_eq!(emits + 1, answers, "every non-no-op answer is audited");
}

#[test]
fn the_ghost_resend_and_the_805_park_write_audit_rows() {
    let prod = production();
    let call = prod
        .find("resend_ghost_unsubscribe(socket, supervisor, sink, throttle, guard, ghost).await;")
        .expect("the resend call");
    assert!(
        prod[call..call + 600].contains("emit_subscription_audit(ghost_resend_audit_event("),
        "the ghost resend must write its audit row"
    );
    let park = prod
        .find("SupervisorAction::Park { reason } => {")
        .expect("the park arm");
    let arm = &prod[park..park + 3_000];
    assert!(arm.contains("if reason == ParkReason::PoolOverflow {"));
    assert!(arm.contains("emit_subscription_audit(overflow_park_audit_event("));
}

/// The process channel installs once; a second install is refused and
/// the first channel keeps receiving.
#[test]
fn install_subscription_audit_is_set_once() {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<WsSubscriptionAuditEvent>(4_096);
    let first = install_subscription_audit(tx);
    let (tx2, _rx2) = tokio::sync::mpsc::channel::<WsSubscriptionAuditEvent>(1);
    assert!(
        !install_subscription_audit(tx2),
        "a second install must be refused"
    );
    if first {
        // Unique marker: other tests in this process may emit too.
        let marker =
            overflow_park_audit_event(slot(DhanEndpointType::Depth200, 31), Some(4_242), 7);
        emit_subscription_audit(marker);
        let mut found = false;
        while let Ok(event) = rx.try_recv() {
            if event == marker {
                found = true;
                break;
            }
        }
        assert!(found, "the installed channel must receive the emit");
    }
}
