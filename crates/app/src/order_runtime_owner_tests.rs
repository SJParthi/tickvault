#![cfg(test)]
//! Tests of the order runtime's half of the owner's buttons.

use super::*;
use proptest::prelude::*;
use secrecy::SecretString;
use tickvault_common::order_types::{OrderType, OrderValidity, ProductType};
use tickvault_common::owner_control::{Action, OwnerControl};
use tickvault_common::types::ExchangeSegment;
use tickvault_trading::oms::{
    OmsError, OrderApiClient, OrderRateLimiter, PlaceOrderRequest, TokenProvider,
};

struct NoToken;
impl TokenProvider for NoToken {
    fn get_access_token(&self) -> Result<SecretString, OmsError> {
        Ok(SecretString::from("paper"))
    }
}

fn oms() -> OrderManagementSystem {
    OrderManagementSystem::new(
        OrderApiClient::new(
            reqwest::Client::new(),
            "https://api.dhan.co/v2".to_owned(),
            "100".to_owned(),
        ),
        OrderRateLimiter::new(10),
        Box::new(NoToken),
        "100".to_owned(),
    )
}

fn risk() -> RiskEngine {
    RiskEngine::new(2.0, 100, 1_000_000.0)
}

/// A context whose buttons are on, with its state file in a fresh folder.
fn ctx(tag: &str) -> (RuntimeCtx, std::path::PathBuf) {
    let ctx = super::super::tests::make_ctx();
    let dir = std::env::temp_dir().join(format!("tv-owner-rt-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    ctx.owner.load(&dir.join("s.json"), now_ist());
    (ctx, dir)
}

fn now_utc() -> i64 {
    chrono::Utc::now().timestamp()
}

fn now_ist() -> i64 {
    (now_utc() + IST_UTC_OFFSET_SECONDS_I64) * NANOS_PER_SEC
}

fn order(side: TransactionType, sid: u64) -> PlaceOrderRequest {
    PlaceOrderRequest {
        security_id: sid,
        exchange_segment: ExchangeSegment::IdxI,
        transaction_type: side,
        order_type: OrderType::Limit,
        product_type: ProductType::Intraday,
        validity: OrderValidity::Day,
        quantity: 1,
        price: 100.0,
        trigger_price: 0.0,
        lot_size: 1,
        expiry_date: None,
    }
}

fn press(owner: &OwnerControl, a: &Action, id: &str) {
    assert!(owner.apply(a, id, now_ist()).is_ok(), "{a:?}");
}

#[tokio::test]
async fn test_drive_owner_does_nothing_while_switched_off() {
    let ctx = super::super::tests::make_ctx();
    let (mut o, mut r, mut b) = (oms(), risk(), BookState::new());
    r.manual_halt();
    drive_owner(
        &mut OwnerSync::default(),
        &mut o,
        &mut r,
        &mut b,
        &ctx,
        now_utc(),
    )
    .await;
    assert!(r.is_halted(), "a halt from anywhere else is not touched");
    assert_eq!(ctx.owner.runtime(now_ist()), None, "no report");
}

#[tokio::test]
async fn test_drive_owner_stop_halts_cancels_entries_keeps_exits_and_resume_releases() {
    let (ctx, dir) = ctx("stop");
    let (mut o, mut r, mut b) = (oms(), risk(), BookState::new());
    let mut sync = OwnerSync::default();
    // Long 1 lot of 7: the sell is an exit, the buy of 8 an entry.
    r.record_fill_in_segment(7, ExchangeSegment::IdxI, 1, 100.0, 75);
    let exit = o
        .place_order(order(TransactionType::Sell, 7))
        .await
        .unwrap();
    let entry = o.place_order(order(TransactionType::Buy, 8)).await.unwrap();
    press(ctx.owner, &Action::Stop, "s1");
    drive_owner(&mut sync, &mut o, &mut r, &mut b, &ctx, now_utc()).await;
    assert!(r.is_halted());
    assert!(o.order(&entry).is_some_and(|x| x.is_terminal()));
    assert!(
        o.order(&exit).is_some_and(|x| !x.is_terminal()),
        "an exit stays"
    );
    let seen = ctx.owner.runtime(now_ist()).expect("reported"); // APPROVED: test
    assert_eq!((seen.seq, seen.halt), (ctx.owner.seq(), RuntimeHalt::Owner));
    assert_eq!(seen.open_positions, 1);
    // The daily reset clears the halt; the stop still holds.
    r.reset_daily();
    drive_owner(&mut sync, &mut o, &mut r, &mut b, &ctx, now_utc()).await;
    assert!(ctx.owner.is_stopped());
    press(ctx.owner, &Action::Stop, "s2");
    drive_owner(&mut sync, &mut o, &mut r, &mut b, &ctx, now_utc()).await;
    assert!(r.is_halted(), "a new press halts again");
    let seq = ctx.owner.seq();
    press(ctx.owner, &Action::Resume { seq }, "r1");
    drive_owner(&mut sync, &mut o, &mut r, &mut b, &ctx, now_utc()).await;
    assert!(!r.is_halted());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Counts the halt messages.
#[derive(Clone, Default)]
struct Messages(std::sync::Arc<std::sync::atomic::AtomicUsize>);
impl tickvault_trading::risk::engine::RiskAlertSink for Messages {
    fn fire_risk_halt(&self, _reason: &'static str) {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}
impl Messages {
    fn sent(&self) -> usize {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// Regression (24 Dec 2026 audit): a stop kept overnight sent the Critical
/// halt message again at every morning start. It halts, with no message; a
/// new press sends one.
#[tokio::test]
async fn test_regression_a_stop_kept_overnight_halts_again_without_a_second_message() {
    let (monday, dir) = ctx("overnight");
    let messages = Messages::default();
    let (mut o, mut r, mut b) = (oms(), risk(), BookState::new());
    r.set_alert_sink(Box::new(messages.clone()));
    let mut sync = OwnerSync::default();
    press(monday.owner, &Action::Stop, "s1");
    for _ in 0..500 {
        drive_owner(&mut sync, &mut o, &mut r, &mut b, &monday, now_utc()).await;
        if monday.owner.stop_told() && !monday.owner.needs_save() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(r.is_halted());
    assert!(monday.owner.stop_told() && !monday.owner.needs_save());
    assert_eq!(messages.sent(), 1, "the press itself");

    // The 16:00 reset cleared the engine's halt; two mornings, new processes.
    for morning in ["tuesday", "wednesday"] {
        let next = super::super::tests::make_ctx();
        next.owner.load(&dir.join("s.json"), now_ist());
        let (mut o, mut r, mut b) = (oms(), risk(), BookState::new());
        r.set_alert_sink(Box::new(messages.clone()));
        let mut sync = OwnerSync::default();
        for _ in 0..3 {
            drive_owner(&mut sync, &mut o, &mut r, &mut b, &next, now_utc()).await;
        }
        assert!(r.is_halted(), "{morning}: the stop still acts");
        assert!(r.owner_stop_in_force() && next.owner.is_stopped());
        assert_eq!(messages.sent(), 1, "{morning}");
        if morning == "wednesday" {
            r.reset_daily();
            press(next.owner, &Action::Stop, "s2");
            drive_owner(&mut sync, &mut o, &mut r, &mut b, &next, now_utc()).await;
            assert!(r.is_halted());
            assert_eq!(messages.sent(), 2, "a new press is a new event");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Two notes close together are both saved at once: the wait between saves is
/// for a write that failed, and the page says "NOT SAVED yet" until then.
#[tokio::test]
async fn test_a_told_stop_and_an_ended_close_are_saved_without_the_retry_wait() {
    let (ctx, dir) = ctx("save-now");
    let (mut o, mut r, mut b) = (oms(), risk(), BookState::new());
    let mut sync = OwnerSync::default();
    press(ctx.owner, &Action::Stop, "s1");
    press(ctx.owner, &Action::CloseAll, "c1");
    let started = Instant::now();
    for round in ["close", "stop again"] {
        for _ in 0..500 {
            drive_owner(&mut sync, &mut o, &mut r, &mut b, &ctx, now_utc()).await;
            if ctx.owner.stop_told()
                && ctx.owner.close_pending().is_none()
                && !ctx.owner.needs_save()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(ctx.owner.stop_told() && !ctx.owner.needs_save(), "{round}");
        assert_eq!(ctx.owner.close_pending(), None, "{round}");
        if round == "close" {
            press(ctx.owner, &Action::Stop, "s2");
            assert!(!ctx.owner.stop_told());
        }
    }
    assert!(started.elapsed() < Duration::from_secs(SAVE_RETRY_SECS));
    let _ = std::fs::remove_dir_all(&dir);
}

/// A stop pressed while a loss halt already held trading sent no message of
/// its own, so its first one is still owed when it halts by itself.
#[tokio::test]
async fn test_a_stop_pressed_under_a_loss_halt_still_sends_its_first_message() {
    let (ctx, dir) = ctx("under-loss");
    let messages = Messages::default();
    let (mut o, mut r, mut b) = (oms(), risk(), BookState::new());
    r.record_fill_in_segment(7, ExchangeSegment::IdxI, 1, 400.0, 100);
    r.record_fill_in_segment(7, ExchangeSegment::IdxI, -1, 100.0, 100);
    assert!(r.evaluate_daily_loss_halt());
    r.set_alert_sink(Box::new(messages.clone()));
    press(ctx.owner, &Action::Stop, "s1");
    let mut sync = OwnerSync::default();
    drive_owner(&mut sync, &mut o, &mut r, &mut b, &ctx, now_utc()).await;
    assert!(!ctx.owner.stop_told());
    assert_eq!(messages.sent(), 0);
    r.reset_daily();
    drive_owner(
        &mut OwnerSync::default(),
        &mut o,
        &mut r,
        &mut b,
        &ctx,
        now_utc(),
    )
    .await;
    assert!(r.is_halted());
    assert_eq!(messages.sent(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn test_resume_is_refused_while_the_loss_limit_is_broken_even_under_the_owners_stop() {
    let (ctx, dir) = ctx("loss");
    let (mut o, mut r, mut b) = (oms(), risk(), BookState::new());
    let mut sync = OwnerSync::default();
    press(ctx.owner, &Action::Stop, "s1");
    drive_owner(&mut sync, &mut o, &mut r, &mut b, &ctx, now_utc()).await;
    // A 30,000 rupee loss on a 20,000 limit, booked under the stop.
    r.record_fill_in_segment(7, ExchangeSegment::IdxI, 1, 400.0, 100);
    r.record_fill_in_segment(7, ExchangeSegment::IdxI, -1, 100.0, 100);
    drive_owner(&mut sync, &mut o, &mut r, &mut b, &ctx, now_utc()).await;
    let seq = ctx.owner.seq();
    assert_eq!(
        ctx.owner.apply(&Action::Resume { seq }, "r1", now_ist()),
        Err(tickvault_common::owner_control::Refusal::LossLimitBroken)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Regression (2026-12-24): the limit crossed under the owner's stop, then the
/// price came back: the resume used to open new trades the same day.
#[tokio::test]
async fn test_regression_resume_is_refused_after_a_loss_that_came_back_under_the_stop() {
    let (ctx, dir) = ctx("loss-back");
    let (mut o, mut r, mut b) = (oms(), risk(), BookState::new());
    let mut sync = OwnerSync::default();
    let seg = ExchangeSegment::IdxI;
    r.record_fill_in_segment(7, seg, 1, 400.0, 100);
    press(ctx.owner, &Action::Stop, "s1");
    drive_owner(&mut sync, &mut o, &mut r, &mut b, &ctx, now_utc()).await;
    for price in [100.0, 399.0] {
        r.update_market_price_in_segment(7, seg, price);
        // The runtime judges the loss after each batch of prices.
        r.evaluate_daily_loss_halt();
    }
    drive_owner(&mut sync, &mut o, &mut r, &mut b, &ctx, now_utc()).await;
    assert!(!r.daily_loss_limit_broken(), "inside the limit again");
    let seq = ctx.owner.seq();
    assert_eq!(
        ctx.owner.apply(&Action::Resume { seq }, "r1", now_ist()),
        Err(tickvault_common::owner_control::Refusal::HaltedForOtherReason)
    );
    assert_eq!(r.halt_reason(), Some(RiskBreach::MaxDailyLossExceeded));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn test_close_everything_is_flat_only_when_the_book_is_empty() {
    let (ctx, dir) = ctx("close");
    let (mut o, mut r, mut b) = (oms(), risk(), BookState::new());
    let mut sync = OwnerSync::default();
    r.record_fill_in_segment(7, ExchangeSegment::IdxI, 1, 100.0, 75);
    press(ctx.owner, &Action::CloseAll, "c1");
    drive_owner(&mut sync, &mut o, &mut r, &mut b, &ctx, now_utc()).await;
    assert!(
        ctx.owner.close_pending().is_some(),
        "one position still open"
    );
    r.record_fill_in_segment(7, ExchangeSegment::IdxI, -1, 100.0, 75);
    // A save of the press may still hold the state on its own thread; the
    // runtime then asks again on its next tick, never waits.
    for _ in 0..1_000 {
        drive_owner(&mut sync, &mut o, &mut r, &mut b, &ctx, now_utc()).await;
        if ctx.owner.close_pending().is_none() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let close = ctx.owner.snapshot().doc.close.expect("kept"); // APPROVED: test
    assert_eq!(close.outcome, Some(CloseOutcome::Flat));
    assert!(ctx.owner.is_stopped(), "still stopped after a close");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The chain is told each open position once per close, a flat one never, so
/// a position restored after a restart is closed too. A full channel is
/// tried again.
#[tokio::test]
async fn test_close_everything_tells_the_chain_what_the_book_holds() {
    let (mut ctx, dir) = ctx("told");
    let (tx, mut rx) = tickvault_core::websocket::frame_ring::frame_ring::<PositionReport>(1);
    rx.set_busy_polling(true);
    ctx.live_fill_positions = Some(tx);
    let (mut o, mut r, mut b) = (oms(), risk(), BookState::new());
    let mut sync = OwnerSync::default();
    let seg = ExchangeSegment::NseFno;
    r.record_fill_in_segment(7, seg, -2, 100.0, 75);
    r.record_fill_in_segment(8, seg, 1, 100.0, 75);
    r.record_fill_in_segment(8, seg, -1, 100.0, 75);
    drive_owner(&mut sync, &mut o, &mut r, &mut b, &ctx, now_utc()).await;
    assert!(rx.try_recv().is_none(), "nothing before the press");
    press(ctx.owner, &Action::CloseAll, "c1");
    for _ in 0..2 {
        drive_owner(&mut sync, &mut o, &mut r, &mut b, &ctx, now_utc()).await;
    }
    let told = rx.try_recv().map(|p| {
        (
            p.security_id,
            p.segment,
            p.expected_shares,
            p.runtime_net_shares,
        )
    });
    assert_eq!(told, Some((7, seg.binary_code(), 0, -150)));
    assert!(rx.try_recv().is_none(), "once, and never a flat one");
    let _ = std::fs::remove_dir_all(&dir);
}

proptest! {
    /// "Closed" is never said over an open position, an open entry, a lost
    /// book or a reset day.
    #[test]
    fn proptest_close_outcome_never_claims_flat_wrongly(
        day_over in any::<bool>(), known in any::<bool>(), open in 0usize..4, entries in 0usize..3
    ) {
        let got = close_outcome(day_over, known, open, entries);
        prop_assert_eq!(
            got == Some(CloseOutcome::Flat),
            !day_over && known && open == 0 && entries == 0
        );
        prop_assert_eq!(got == Some(CloseOutcome::ClearedByDailyReset), day_over);
    }
}
