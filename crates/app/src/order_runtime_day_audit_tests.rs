use std::cell::RefCell;

use super::*;
use crate::order_runtime::tests::{make_ctx, make_oms};
use crate::order_runtime::{
    BookState, MarkUpdate, SelfTestPhase, SelfTestState, book_watch, process_mark,
};

const SEG: ExchangeSegment = ExchangeSegment::NseFno;
const DAY_NS: i64 = 86_400 * 1_000_000_000;

thread_local! {
    /// What this test's thread handed to the writer; `#[tokio::test]` runs on
    /// one thread.
    static SENT: RefCell<Vec<Record>> = const { RefCell::new(Vec::new()) };
}

pub(super) fn note_sent(record: &Record) {
    SENT.with(|s| s.borrow_mut().push(record.clone()));
}

fn take_sent() -> Vec<Record> {
    SENT.with(|s| std::mem::take(&mut *s.borrow_mut()))
}

fn order_rows(sent: &[Record]) -> Vec<OrderAuditRow> {
    let mut rows: Vec<OrderAuditRow> = sent
        .iter()
        .filter_map(|r| match r {
            Record::Orders(rows) => Some(rows.clone()),
            Record::DayPnl(_) => None,
        })
        .flatten()
        .collect();
    rows.sort_by_key(|r| r.security_id);
    rows
}

fn day_rows(sent: &[Record]) -> Vec<PnlAuditRow> {
    sent.iter()
        .filter_map(|r| match r {
            Record::DayPnl(row) => Some(row.clone()),
            Record::Orders(_) => None,
        })
        .collect()
}

fn risk() -> RiskEngine {
    RiskEngine::new(2.0, 100, 1_000_000.0)
}

/// IST nanoseconds of 16:00 on a date.
fn four_pm(y: i32, m: u32, d: u32) -> i64 {
    chrono::NaiveDate::from_ymd_opt(y, m, d)
        .and_then(|day| day.and_hms_opt(16, 0, 0))
        .and_then(|t| t.and_utc().timestamp_nanos_opt())
        .expect("valid date")
}

/// The production setup: the live paper chain is off, so its events channel
/// is not there. Until 2026-12-24 a reset then left only log lines: no profit
/// of the day and no row of the positions it wiped.
#[tokio::test]
async fn test_regression_a_reset_with_the_paper_chain_off_keeps_the_profit_and_the_positions() {
    let ctx = make_ctx();
    assert!(ctx.live_fill_events.is_none());
    let _ = take_sent();
    let mut r = risk();
    // Booked: bought at 100, sold at 110, one lot of 75.
    r.record_fill_in_segment(9, SEG, 1, 100.0, 75);
    r.record_fill_in_segment(9, SEG, -1, 110.0, 75);
    r.record_fill_in_segment(7, SEG, 2, 100.0, 75);
    r.update_market_price_in_segment(7, SEG, 90.0);
    r.record_fill_in_segment(8, SEG, -1, 50.0, 75);
    let mut oms = make_oms();
    let mut book = BookState::new();
    let mut self_test = SelfTestState::new();
    book_watch::reset_day(&mut r, &mut oms, &mut book, &mut self_test, &ctx);
    assert_eq!(r.open_position_count(), 0, "the book is wiped");

    let sent = take_sent();
    let days = day_rows(&sent);
    assert_eq!(days.len(), 1, "one profit row a reset");
    let day = &days[0];
    assert_eq!(day.snapshot_kind.as_str(), "on_eod");
    assert_eq!((day.security_id, day.exchange_segment), (0, "ALL"));
    assert!((day.realized_pnl - 750.0).abs() < 1e-6, "{day:?}");
    assert!((day.unrealized_pnl + 1_500.0).abs() < 1e-6, "{day:?}");
    assert_eq!(day.open_positions, Some(2));
    assert_eq!(day.mode, "paper");
    assert_eq!(day.trading_date_ist_nanos.rem_euclid(DAY_NS), 0);

    let rows = order_rows(&sent);
    assert_eq!(rows.len(), 2, "one row a position: {rows:?}");
    assert_eq!(rows[0].event, OrderAuditEvent::PositionCleared);
    assert_ne!(rows[0].order_id, rows[1].order_id, "the key keeps both");
    assert_eq!((rows[0].security_id, rows[0].quantity), (7, 150));
    assert_eq!(rows[0].transaction_type, "SELL");
    assert_eq!(rows[0].exchange_segment, "NSE_FNO");
    assert_eq!(rows[0].price, 90.0);
    assert_eq!(
        rows[0].detail,
        "daily_reset;not_sold;open_pnl=-1500.00;avg_entry=100.00"
    );
    assert_eq!((rows[1].transaction_type, rows[1].price), ("BUY", 0.0));
    assert_eq!(
        rows[1].detail,
        "daily_reset;not_sold;never_priced;avg_entry=50.00"
    );
}

/// With the chain on, its table holds the position and `order_audit` does not
/// repeat it; a full channel falls back to `order_audit`.
#[tokio::test]
async fn test_send_orders_gets_a_cleared_position_only_when_the_chain_took_none() {
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let mut ctx = make_ctx();
    ctx.live_fill_events = Some(tx);
    let _ = take_sent();
    for wanted in [0, 1] {
        let mut r = risk();
        r.record_fill_in_segment(7, SEG, 1, 100.0, 75);
        let mut oms = make_oms();
        let mut book = BookState::new();
        let mut self_test = SelfTestState::new();
        book_watch::reset_day(&mut r, &mut oms, &mut book, &mut self_test, &ctx);
        // The first row fills the channel's only slot.
        let sent = take_sent();
        assert_eq!(order_rows(&sent).len(), wanted);
        assert_eq!(day_rows(&sent).len(), 1);
    }
    assert!(rx.try_recv().is_ok());
    assert!(rx.try_recv().is_err());
}

/// The self-test's two orders, placed and filled by the runtime from marks,
/// leave four rows.
#[tokio::test]
async fn test_note_placed_and_note_filled_write_a_row_for_every_self_test_order() {
    let ctx = make_ctx();
    let _ = take_sent();
    let mut oms = make_oms();
    let mut r = risk();
    let mut book = BookState::new();
    let mut self_test = SelfTestState::new();
    self_test.phase = SelfTestPhase::AwaitingMark;
    self_test.started_at = std::time::Instant::now();
    for price in [100.0, 101.5] {
        let mark = MarkUpdate {
            security_id: 13,
            segment_code: 0,
            price,
        };
        process_mark(
            &mut oms,
            &mut r,
            &mut book,
            &mut self_test,
            &ctx,
            mark,
            true,
            None,
        )
        .await;
    }
    assert_eq!(self_test.phase, SelfTestPhase::Idle);
    let rows = order_rows(&take_sent());
    let seen: Vec<(&str, &str, f64)> = rows
        .iter()
        .map(|r| (r.event.as_str(), r.transaction_type, r.price))
        .collect();
    assert_eq!(
        seen,
        [
            ("placed", "BUY", 0.0),
            ("filled", "BUY", 100.0),
            ("placed", "SELL", 0.0),
            ("filled", "SELL", 101.5),
        ]
    );
    for row in &rows {
        assert!(row.order_id.starts_with("PAPER-"), "{row:?}");
        assert!(!row.correlation_id.is_empty(), "{row:?}");
        assert_eq!((row.security_id, row.exchange_segment), (13, "IDX_I"));
        assert_eq!((row.quantity, row.mode), (1, "paper"));
    }
    assert_eq!(rows[0].order_id, rows[1].order_id);
    assert_ne!(rows[0].order_id, rows[2].order_id);
}

/// An unknown order writes nothing.
#[tokio::test]
async fn test_note_placed_ignores_an_order_the_book_does_not_hold() {
    let _ = take_sent();
    note_placed(&make_ctx(), &make_oms(), "PAPER-404");
    assert!(take_sent().is_empty());
}

/// Quantity and price at their edges: a fill is booked in whole lots.
#[tokio::test]
async fn test_cleared_row_and_day_row_at_the_edges() {
    let mut r = risk();
    r.record_fill_in_segment(7, SEG, 1, 0.05, 0);
    let pos = *r.position_in_segment(7, SEG).expect("open");
    let row = cleared_row((7, SEG), &pos, Some(0.05));
    assert_eq!(
        (row.quantity, row.price),
        (1, 0.05),
        "a lot of 0 counts as 1"
    );
    assert_eq!((row.outcome, row.order_status), ("cleared", "not_sold"));
    let row = cleared_row((u64::MAX, SEG), &pos, None);
    assert_eq!(row.security_id, -1, "an id past the column is not guessed");

    let midnight = four_pm(2026, 11, 2) - 16 * 3_600 * 1_000_000_000;
    for (now, date) in [
        (midnight - 1, midnight - DAY_NS),
        (midnight, midnight),
        (midnight + DAY_NS - 1, midnight),
    ] {
        let row = day_row(&r, false, now);
        assert_eq!((row.ts_ist_nanos, row.trading_date_ist_nanos), (now, date));
        assert_eq!(row.mode, "live");
    }
}

/// An empty book writes its row on a session day only; a book with anything
/// in it always does.
#[tokio::test]
async fn test_day_row_due_skips_only_an_empty_day_without_a_session() {
    let calendar = make_ctx().calendar;
    let (monday, sunday) = (four_pm(2026, 11, 2), four_pm(2026, 11, 1));
    let flat = risk();
    assert!(day_row_due(&calendar, &day_row(&flat, true, monday)));
    assert!(!day_row_due(&calendar, &day_row(&flat, true, sunday)));
    let mut held = risk();
    held.record_fill_in_segment(7, SEG, 1, 100.0, 75);
    assert!(day_row_due(&calendar, &day_row(&held, true, sunday)));
}

/// A reset just after midnight closes the day before: its row was dated the
/// new day, or not written when that day has no session.
#[tokio::test]
async fn test_regression_note_day_end_row_after_midnight_belongs_to_the_day_it_closes() {
    let calendar = make_ctx().calendar;
    let friday = four_pm(2026, 11, 6);
    let midnight = ist_midnight_nanos(friday) + DAY_NS;
    for now in [friday, midnight - 1, midnight, midnight + 60_000_000_000] {
        let row = closing_row(&risk(), true, now);
        assert_eq!(row.ts_ist_nanos, now);
        assert_eq!(row.trading_date_ist_nanos, ist_midnight_nanos(friday));
        assert!(day_row_due(&calendar, &row), "Friday had a session: {now}");
    }
}

/// A test runtime has no safety file: nothing is started, so no table is
/// asked for (a task needs a runtime, and there is none here).
#[test]
fn test_ensure_table_at_start_and_note_day_end_start_no_task_without_a_safety_file_no_panic() {
    let ctx = make_ctx();
    ensure_table_at_start(&ctx);
    note_day_end(&ctx, &risk(), true);
}

/// A row of this moment carries its own IST day and nothing invented.
#[test]
fn test_base_row_and_ist_midnight_nanos_name_the_same_day() {
    let row = base_row(true, FEED);
    assert_eq!(
        row.trading_date_ist_nanos,
        ist_midnight_nanos(row.ts_ist_nanos)
    );
    assert_eq!((row.mode, row.feed), ("paper", "dhan"));
    assert_eq!((row.security_id, row.quantity, row.price), (-1, 0, 0.0));
    assert_eq!(ist_midnight_nanos(DAY_NS), DAY_NS);
    assert_eq!(ist_midnight_nanos(DAY_NS - 1), 0);
}
