#![cfg(test)]
//! The runtime's square-off backstop, on a dry-run order system.

use std::sync::atomic::{AtomicBool, AtomicU64};

use proptest::prelude::*;
use secrecy::SecretString;
use tickvault_common::config::ApplicationConfig;
use tickvault_common::trading_calendar::TradingCalendar;
use tickvault_core::notification::NotificationService;
use tickvault_trading::oms::{OmsError, OrderApiClient, OrderRateLimiter, TokenProvider};
use tokio::sync::{Notify, mpsc};

use super::*;

const SEG: ExchangeSegment = ExchangeSegment::NseFno;
const PLAN_DAY: i64 = 20_594;
const SQUARE_OFF: i64 = 54_600;
const BACKSTOP: i64 = SQUARE_OFF + 123;

/// The UTC second of IST second-of-day `sod` on the plan's day.
fn utc(sod: i64) -> i64 {
    PLAN_DAY * 86_400 + sod - 19_800
}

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

fn ctx(events: mpsc::Sender<LiveOrderEvent>) -> RuntimeCtx {
    use figment::Figment;
    use figment::providers::{Format, Toml};
    let path = if std::path::Path::new("config/base.toml").exists() {
        "config/base.toml"
    } else {
        "../../config/base.toml"
    };
    let config: Arc<ApplicationConfig> = Arc::new(
        Figment::new()
            .merge(Toml::file(path))
            .extract()
            .expect("config/base.toml must parse"),
    );
    let calendar =
        Arc::new(TradingCalendar::from_config(&config.trading).expect("calendar builds"));
    RuntimeCtx {
        config,
        notifier: NotificationService::disabled(),
        calendar,
        marks_wanted: Arc::new(AtomicBool::new(false)),
        marks_dropped: Arc::new(AtomicU64::new(0)),
        token_handle: Arc::new(arc_swap::ArcSwap::from_pointee(None)),
        client_id: "100".to_owned(),
        auth_notify: Arc::new(Notify::new()),
        leg_pnl_tx: None,
        live_fill_events: Some(events),
        live_fill_positions: None,
        square_off: None,
        safety: crate::trade_safety::default_switch(),
        ban: crate::fno_ban::default_gate(),
        owner: crate::owner_trading::default_control(),
        safety_state_path: None,
    }
}

/// The strategy trades 1 and 2, 25 shares a lot; 9 is somebody else's.
fn plan() -> Arc<SquareOffPlan> {
    Arc::new(SquareOffPlan {
        trading_day: PLAN_DAY,
        square_off_sod: SQUARE_OFF,
        backstop_sod: BACKSTOP,
        recipe: "toy".to_owned(),
        recipe_version: 1,
        contracts: [1u64, 2]
            .into_iter()
            .map(|id| {
                (
                    InstrumentKey {
                        security_id: id,
                        exchange_segment: SEG.binary_code(),
                    },
                    ContractSpec {
                        tick_paise: 5,
                        lot_size: 25,
                        symbol: format!("C{id}"),
                    },
                )
            })
            .collect(),
    })
}

fn mark(id: u64, price: f64) -> PaperCmd {
    PaperCmd::Mark {
        security_id: id,
        segment: SEG,
        price,
    }
}

/// 1 is 2 lots long at 100, 2 is 3 lots short at 50, 9 is 1 lot long.
fn risk() -> RiskEngine {
    let mut r = RiskEngine::new(50.0, 100, 1_000_000.0);
    r.record_fill_in_segment(1, SEG, 2, 100.0, 25);
    r.record_fill_in_segment(2, SEG, -3, 50.0, 25);
    r.record_fill_in_segment(9, SEG, 1, 10.0, 1);
    r
}

fn rows(rx: &mut mpsc::Receiver<LiveOrderEvent>) -> Vec<LiveOrderEvent> {
    let mut v = Vec::new();
    while let Ok(r) = rx.try_recv() {
        v.push(r);
    }
    v
}

#[test]
fn test_worst_close_table() {
    let seen = |last, since| Some(Seen { last, since });
    // Traded since the square-off: the worst of it.
    assert_eq!(
        worst_close(-1, 50.0, seen(52.0, Some((60.0, 45.0)))),
        Some(60.0)
    );
    assert_eq!(
        worst_close(1, 50.0, seen(52.0, Some((60.0, 45.0)))),
        Some(45.0)
    );
    // Nothing since: the last close or the entry, whichever is worse.
    assert_eq!(worst_close(-1, 50.0, seen(40.0, None)), Some(50.0));
    assert_eq!(worst_close(-1, 50.0, seen(70.0, None)), Some(70.0));
    assert_eq!(worst_close(1, 50.0, seen(40.0, None)), Some(40.0));
    assert_eq!(worst_close(1, 50.0, seen(70.0, None)), Some(50.0));
    // An unknown entry is not a price.
    assert_eq!(worst_close(1, 0.0, seen(40.0, None)), Some(40.0));
    assert_eq!(worst_close(1, f64::NAN, seen(40.0, None)), Some(40.0));
    // Never a price at all: nothing is made up, not even from the entry.
    assert_eq!(worst_close(1, 50.0, None), None);
}

proptest! {
    /// Never better for the position than any close seen since the square-off.
    #[test]
    fn proptest_note_cmd_worst_close_is_never_flattering(
        closes in proptest::collection::vec((0i64..200, 1u32..100_000), 1..40),
        entry in 1u32..100_000,
        short in any::<bool>(),
    ) {
        let mut arm = SquareOffArm::new(Some(plan()));
        let mut sorted = closes.clone();
        sorted.sort_by_key(|c| c.0);
        for (t, paise) in &sorted {
            arm.note_cmd(&mark(1, f64::from(*paise) / 100.0), utc(SQUARE_OFF - 100 + t));
        }
        let entry = f64::from(entry) / 100.0;
        let net = if short { -1 } else { 1 };
        let got = worst_close(net, entry, arm.seen.get(&(1, SEG)).copied()).expect("a price");
        let since: Vec<f64> = sorted
            .iter()
            .filter(|c| c.0 >= 100)
            .map(|c| f64::from(c.1) / 100.0)
            .collect();
        let last = f64::from(sorted[sorted.len() - 1].1) / 100.0;
        let against = if since.is_empty() {
            vec![last, entry]
        } else {
            since
        };
        let honest = against
            .iter()
            .all(|p| if short { got >= *p } else { got <= *p });
        prop_assert!(honest, "{} against {:?}, short {}", got, against, short);
    }
}

#[test]
fn test_note_cmd_keeps_nothing_without_a_plan_or_a_price() {
    let mut off = SquareOffArm::new(None);
    off.note_cmd(&mark(1, 10.0), utc(SQUARE_OFF));
    assert!(off.seen.is_empty());
    let mut on = SquareOffArm::new(Some(plan()));
    for bad in [f64::NAN, f64::INFINITY, 0.0, -1.0] {
        on.note_cmd(&mark(1, bad), utc(SQUARE_OFF));
    }
    assert!(on.seen.is_empty());
}

/// The strategy's long and short are closed once at the worst close seen, the
/// other position is left alone, and nothing happens before the backstop.
#[tokio::test]
async fn test_tick_closes_leftovers_at_the_worst_price_after_the_backstop() {
    let (tx, mut rx) = mpsc::channel(64);
    let ctx = ctx(tx);
    let (mut oms, mut risk, mut book) = (oms(), risk(), BookState::new());
    let mut arm = SquareOffArm::new(Some(plan()));
    arm.note_cmd(&mark(1, 110.0), utc(SQUARE_OFF - 5));
    arm.note_cmd(&mark(1, 95.0), utc(SQUARE_OFF + 5));
    arm.note_cmd(&mark(1, 105.0), utc(SQUARE_OFF + 9));
    // 2 last traded before the square-off, below its entry.
    arm.note_cmd(&mark(2, 40.0), utc(SQUARE_OFF - 300));
    for before in [SQUARE_OFF - 1, BACKSTOP - 1] {
        arm.tick(&mut oms, &mut risk, &mut book, &ctx, utc(before))
            .await;
    }
    assert!(rows(&mut rx).is_empty());
    assert_eq!(risk.open_position_count(), 3);
    arm.tick(&mut oms, &mut risk, &mut book, &ctx, utc(BACKSTOP))
        .await;
    assert_eq!(risk.net_lots_for_in_segment(1, SEG), 0);
    assert_eq!(risk.net_lots_for_in_segment(2, SEG), 0);
    assert_eq!(
        risk.net_lots_for_in_segment(9, SEG),
        1,
        "not the strategy's"
    );
    let got = rows(&mut rx);
    let fills: Vec<(i64, Option<i64>, Option<i64>)> = got
        .iter()
        .filter(|r| r.event == LiveOrderEventKind::Fill)
        .map(|r| (r.security_id, r.fill_qty, r.avg_price_paise))
        .collect();
    assert_eq!(
        fills,
        vec![(1, Some(50), Some(9_500)), (2, Some(75), Some(5_000))]
    );
    let sq: Vec<&LiveOrderEvent> = got
        .iter()
        .filter(|r| r.event == LiveOrderEventKind::SquareOff)
        .collect();
    assert_eq!(sq.len(), 2);
    assert!(sq[0].signal_id != sq[1].signal_id);
    assert_eq!(
        sq[0].candle_end_ist_nanos,
        Some((PLAN_DAY * 86_400 + SQUARE_OFF) * 1_000_000_000)
    );
    arm.tick(&mut oms, &mut risk, &mut book, &ctx, utc(BACKSTOP + 60))
        .await;
    assert!(rows(&mut rx).is_empty(), "closed once");
}

/// No price was ever seen: the position stays open, and the daily reset's row
/// says so. Another day's plan closes nothing.
#[tokio::test]
async fn test_tick_never_makes_up_a_price_and_before_daily_reset_writes_the_leftover() {
    let (tx, mut rx) = mpsc::channel(64);
    let ctx = ctx(tx);
    let (mut oms, mut risk, mut book) = (oms(), risk(), BookState::new());
    let mut arm = SquareOffArm::new(Some(plan()));
    arm.note_cmd(&mark(2, 60.0), utc(SQUARE_OFF + 1));
    arm.tick(&mut oms, &mut risk, &mut book, &ctx, utc(BACKSTOP) + 86_400)
        .await;
    assert_eq!(risk.open_position_count(), 3, "another day");
    arm.tick(&mut oms, &mut risk, &mut book, &ctx, utc(BACKSTOP))
        .await;
    assert_eq!(risk.net_lots_for_in_segment(1, SEG), 2, "still open");
    assert_eq!(risk.net_lots_for_in_segment(2, SEG), 0);
    assert!(arm.logged);
    rows(&mut rx);
    arm.before_daily_reset(&risk, &ctx);
    let got = rows(&mut rx);
    assert_eq!(got.len(), 1, "9 is not the strategy's");
    assert_eq!((got[0].security_id, got[0].qty), (1, 50));
    assert_eq!(got[0].event, LiveOrderEventKind::SquareOff);
    assert_eq!(got[0].reason.as_deref(), Some("left_open_at_daily_reset"));
    assert!(arm.seen.is_empty() && !arm.logged);
}

/// After a start an option that never trades again has no close here, but the
/// last one of the run before came back with the book: it is closed at the
/// worse of that and its entry, not left open as never priced.
#[tokio::test]
async fn test_regression_tick_closes_on_the_price_restored_with_the_book() {
    let (tx, mut rx) = mpsc::channel(64);
    let ctx = ctx(tx);
    let (mut oms, mut risk, mut book) = (oms(), risk(), BookState::new());
    risk.update_market_price_in_segment(1, SEG, 90.0);
    risk.update_market_price_in_segment(2, SEG, 40.0);
    let mut arm = SquareOffArm::new(Some(plan()));
    for at in [SQUARE_OFF - 1, BACKSTOP] {
        arm.tick(&mut oms, &mut risk, &mut book, &ctx, utc(at))
            .await;
    }
    let fills: Vec<(i64, Option<i64>)> = rows(&mut rx)
        .iter()
        .filter(|r| r.event == LiveOrderEventKind::Fill)
        .map(|r| (r.security_id, r.avg_price_paise))
        .collect();
    assert_eq!(fills, vec![(1, Some(9_000)), (2, Some(5_000))]);
    assert!(!arm.logged, "both had a price");
}

/// A row the full channel did not take makes the day's report read Amber.
#[tokio::test]
async fn test_regression_a_dropped_square_off_row_is_counted_for_the_report() {
    let (tx, _rx) = mpsc::channel(1);
    let ctx = ctx(tx);
    let arm_row = || {
        event_row(
            &plan(),
            (1, SEG),
            2,
            contract(&plan(), (1, SEG)).expect("spec"),
        )
    };
    let lost = crate::live_fill::event_loss::event_rows_lost_on;
    let day = crate::trade_safety::ist_day_now();
    push_row(&ctx, arm_row());
    let before = lost(day);
    push_row(&ctx, arm_row());
    assert!(lost(day) > before || crate::trade_safety::ist_day_now() != day);
}

/// One position still open at the daily reset leaves one `square_off` row,
/// not two: the plan's own with its cost and last price, and the reset's for a
/// position no plan owns.
#[tokio::test]
async fn test_regression_the_daily_reset_writes_one_square_off_row_per_position() {
    let (tx, mut rx) = mpsc::channel(64);
    let mut ctx = ctx(tx);
    ctx.square_off = Some(plan());
    let (mut oms, mut risk, mut book) = (oms(), risk(), BookState::new());
    risk.update_market_price_in_segment(1, SEG, 90.0);
    assert!(owns(ctx.square_off.as_ref(), (1, SEG)));
    assert!(!owns(ctx.square_off.as_ref(), (9, SEG)) && !owns(None, (1, SEG)));
    let mut arm = SquareOffArm::new(ctx.square_off.clone());
    let mut self_test = super::super::SelfTestState::new();
    arm.before_daily_reset(&risk, &ctx);
    super::super::book_watch::reset_day(&mut risk, &mut oms, &mut book, &mut self_test, &ctx);
    let mut got: Vec<_> = rows(&mut rx)
        .into_iter()
        .filter(|r| r.event == LiveOrderEventKind::SquareOff)
        .collect();
    got.sort_by_key(|r| r.security_id);
    assert_eq!(
        got.iter().map(|r| r.security_id).collect::<Vec<_>>(),
        vec![1, 2, 9]
    );
    assert_eq!(
        (got[0].ltp_paise, got[0].avg_price_paise),
        (Some(9_000), Some(10_000))
    );
    assert_eq!(risk.open_position_count(), 0);
}

/// A start after the backstop time leaves the chain its own window first.
#[tokio::test]
async fn test_tick_after_a_late_start_waits_for_the_chain() {
    let (tx, mut rx) = mpsc::channel(64);
    let ctx = ctx(tx);
    let (mut oms, mut risk, mut book) = (oms(), risk(), BookState::new());
    let mut arm = SquareOffArm::new(Some(plan()));
    let start = BACKSTOP + 300;
    arm.note_cmd(&mark(1, 95.0), utc(start));
    arm.note_cmd(&mark(2, 60.0), utc(start));
    for s in [start, start + BACKSTOP - SQUARE_OFF - 1] {
        arm.tick(&mut oms, &mut risk, &mut book, &ctx, utc(s)).await;
    }
    assert!(rows(&mut rx).is_empty());
    let due = start + BACKSTOP - SQUARE_OFF;
    arm.tick(&mut oms, &mut risk, &mut book, &ctx, utc(due))
        .await;
    assert_eq!(risk.open_position_count(), 1, "only the other strategy's");
}

/// After a start the chain is told, once, what the runtime still holds.
#[tokio::test]
async fn test_tick_reports_kept_positions_to_the_chain_once() {
    let (tx, _rx) = mpsc::channel(64);
    let mut ctx = ctx(tx);
    let (pos_tx, mut pos_rx) =
        tickvault_core::websocket::frame_ring::frame_ring::<PositionReport>(8);
    pos_rx.set_busy_polling(true);
    ctx.live_fill_positions = Some(pos_tx);
    let (mut oms, mut risk, mut book) = (oms(), risk(), BookState::new());
    let mut arm = SquareOffArm::new(Some(plan()));
    for s in 0..3 {
        arm.tick(&mut oms, &mut risk, &mut book, &ctx, utc(40_000 + s))
            .await;
    }
    let mut got = Vec::new();
    while let Some(r) = pos_rx.try_recv() {
        got.push((r.security_id, r.expected_shares, r.runtime_net_shares));
    }
    assert_eq!(got, vec![(1, 0, 50), (2, 0, -75)]);
}
