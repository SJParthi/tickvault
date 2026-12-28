#![cfg(test)]
use super::*;
use crate::order_runtime::tests::{make_ctx, make_oms};
use crate::restart_holding::HandbackMsg;
use tickvault_storage::live_order_events_persistence::LiveOrderSide;
use tickvault_trading::safety_state::{SAFETY_STATE_SCHEMA_VERSION, TradingSafetyState};
use tokio::sync::mpsc;

const FNO: ExchangeSegment = ExchangeSegment::NseFno;
/// 2026-05-21 00:00 IST, an ordinary day, as UTC epoch seconds.
const DAY_UTC: i64 = 1_779_321_600 - 19_800;

/// Long 2 lots of 7 (NSE F&O), short 1 lot of 7 (BSE F&O), and 8 closed again.
fn book() -> RiskEngine {
    let mut risk = RiskEngine::new(2.0, 100, 1_000_000.0);
    risk.record_fill_in_segment(7, FNO, 2, 100.0, 75);
    risk.record_fill_in_segment(7, ExchangeSegment::BseFno, -1, 50.0, 20);
    risk.record_fill_in_segment(8, FNO, 1, 10.0, 75);
    risk.record_fill_in_segment(8, FNO, -1, 11.0, 75);
    risk.update_market_price_in_segment(7, FNO, 101.5);
    risk
}

fn file(risk: &RiskEngine, reset_epoch: i64) -> SafetyLoadOutcome {
    SafetyLoadOutcome::Loaded(Box::new(TradingSafetyState {
        schema_version: SAFETY_STATE_SCHEMA_VERSION,
        ist_day_ordinal: reset_epoch,
        reset_epoch,
        saved_at_epoch_secs: 1,
        risk: risk.snapshot_safety_state(),
        oms: make_oms().snapshot_safety_state(),
    }))
}

#[test]
fn test_held_positions_are_signed_shares_per_segment_without_flat_rows() {
    let held = held_positions(&book());
    let got: Vec<(u64, u8, i64, Option<i64>)> = held
        .iter()
        .map(|h| {
            (
                h.key.security_id,
                h.key.exchange_segment,
                h.net_shares,
                h.avg_paise,
            )
        })
        .collect();
    assert_eq!(
        got,
        vec![(7, 2, 150, Some(10_000)), (7, 8, -20, Some(5_000))]
    );
    assert!(held_positions(&RiskEngine::new(2.0, 100, 1.0)).is_empty());
}

/// What the safety file holds outside today's list, and nothing from a file
/// of an earlier day, which the runtime does not restore.
#[test]
fn test_held_outside_skips_listed_flat_and_older_day_contracts() {
    let SafetyLoadOutcome::Loaded(state) = file(&book(), 9) else {
        panic!("loaded"); // APPROVED: test
    };
    let k = |exchange_segment| InstrumentKey {
        security_id: 7,
        exchange_segment,
    };
    let outside = |list: &[InstrumentKey], today| {
        let mut v = crate::restart_holding::held_outside(&state, list, today);
        v.sort_unstable();
        v
    };
    assert_eq!(outside(&[], 10), vec![k(2), k(8)]);
    assert_eq!(outside(&[k(2)], 10), vec![k(8)], "the pair is the key");
    assert_eq!(outside(&[], 9), vec![k(2), k(8)], "after the day's reset");
    assert!(outside(&[], 11).is_empty(), "not restored, not watched");
}

#[tokio::test]
async fn test_begin_hands_over_the_book_and_opens_entries_only_after_the_reset() {
    let ctx = make_ctx();
    let risk = book();
    begin(&ctx, &risk, DAY_UTC + 36_000, None); // no chain: nothing to do
    let h = Arc::new(Handback::default());
    begin(&ctx, &risk, DAY_UTC + 36_000, Some(Arc::clone(&h)));
    assert_eq!(
        h.take(),
        vec![HandbackMsg::Positions(held_positions(&risk))],
        "at 10:00 the entries wait for the check"
    );
    // On summer 2026-05-21, daily reset defers past MCX persist end (23:35 = 84_900),
    // so 17:00 (61_200) is still live MCX and waits for the check, while 23:40 (85_200)
    // is past the daily reset and opens entries.
    let h_eve = Arc::new(Handback::default());
    begin(&ctx, &risk, DAY_UTC + 61_200, Some(Arc::clone(&h_eve)));
    assert_eq!(
        h_eve.take(),
        vec![HandbackMsg::Positions(held_positions(&risk))],
        "at 17:00 MCX is still live so entries wait for the check"
    );
    let h = Arc::new(Handback::default());
    begin(&ctx, &risk, DAY_UTC + 85_200, Some(Arc::clone(&h)));
    let got = h.take();
    assert!(
        matches!(&got[1], HandbackMsg::Verdict(v) if v.gate == EntryGate::Open),
        "at 23:40 past summer MCX reset nothing is left to trade: {got:?}"
    );
}

#[test]
fn test_note_open_at_reset_and_open_with_marks_write_one_row_per_open_position() {
    let (tx, mut rx) = mpsc::channel(8);
    let mut ctx = make_ctx();
    ctx.live_fill_events = Some(tx);
    let risk = book();
    assert_eq!(open_with_marks(&risk).len(), 2);
    note_open_at_reset(&ctx, &risk);
    let mut rows = [
        rx.try_recv().expect("first"),
        rx.try_recv().expect("second"),
    ];
    assert!(rx.try_recv().is_err());
    assert_ne!(rows[0].signal_id, rows[1].signal_id);
    rows.sort_by_key(|r| r.segment.binary_code());
    assert_eq!(rows[0].event, LiveOrderEventKind::Position);
    assert_eq!((rows[0].side, rows[0].qty), (LiveOrderSide::Buy, 150));
    assert_eq!(rows[0].ltp_paise, Some(10_150));
    assert_eq!(
        rows[0].reason.as_deref(),
        Some("open_at_daily_reset;open=2")
    );
    assert_eq!((rows[1].side, rows[1].qty), (LiveOrderSide::Sell, 20));
    assert_eq!(
        rows[1].ltp_paise, None,
        "no price was seen: none is made up"
    );
    note_open_at_reset(&ctx, &RiskEngine::new(2.0, 100, 1.0));
    assert!(rx.try_recv().is_err(), "a flat book writes nothing");
}

#[test]
fn test_note_not_carried_names_positions_only_of_an_older_day() {
    let (tx, mut rx) = mpsc::channel(8);
    let mut ctx = make_ctx();
    ctx.live_fill_events = Some(tx);
    let risk = book();
    assert_eq!(not_carried(&file(&risk, 9), 10).len(), 2);
    assert!(not_carried(&file(&risk, 10), 10).is_empty(), "restored");
    assert!(not_carried(&SafetyLoadOutcome::Absent, 10).is_empty());
    let corrupt = SafetyLoadOutcome::Corrupt {
        reason: "x".to_owned(),
    };
    assert!(not_carried(&corrupt, 10).is_empty());
    note_not_carried(&ctx, &file(&risk, 9), 10);
    assert_eq!(
        rx.try_recv().expect("row").reason.as_deref(),
        Some("not_carried_to_this_day;open=2")
    );
}
