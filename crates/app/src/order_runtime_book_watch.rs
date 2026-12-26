//! What the order runtime still holds, and whether its price can be trusted.
//!
//! - [`HeldWatch`]: when each open position was last priced. A position with
//!   no price for [`HELD_PRICE_STALE_SECS`] in the session, or restored after
//!   a restart and not priced since, makes the runtime refuse orders that ADD
//!   risk (`RiskEngine::set_entry_block`): its loss is not being measured. So
//!   does a book that failed the local reconcile, until it agrees again. An
//!   order that shrinks a position always passes; nothing is halted or paged.
//! - [`reset_day`]: the daily reset, which first writes down the day's profit,
//!   every paper position it is about to forget and every exit still waiting.
//!   A reset the app was off for is written down at the next start
//!   ([`record_reset_while_off`]).
//!
//! A cleared position goes to `live_order_events` while the live paper chain
//! runs, else to `order_audit`: exactly one of them, so it is never lost
//! because that chain is switched off.
//!
//! Cold: once a second and per marked second, never per tick. The once a
//! second walk is O(open positions), O(1) while nothing is held.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use tickvault_common::error_code::ErrorCode;
use tickvault_common::trading_calendar::TradingCalendar;
use tickvault_common::types::ExchangeSegment;
use tickvault_storage::live_order_events_persistence::{
    LIVE_ORDER_EVENTS_FEED_DHAN, LIVE_ORDER_EVENTS_SYMBOL_NA, LiveOrderEvent, LiveOrderEventKind,
    LiveOrderMode, LiveOrderSide,
};
use tickvault_storage::order_audit_persistence::OrderAuditRow;
use tickvault_trading::brutex_host::worst_fill::rupees_to_paise;
use tickvault_trading::oms::OrderManagementSystem;
use tickvault_trading::risk::engine::RiskEngine;
use tickvault_trading::risk::types::{PositionInfo, RiskBreach};
use tickvault_trading::safety_state::{PositionSnapshotEntry, SafetyLoadOutcome};
use tracing::{info, warn};

use super::{
    BookState, LegPnlKind, RuntimeCtx, SelfTestState, day_audit, emit_leg_pnl, live_fill_arm,
    square_off_arm,
};

/// Seconds without a price, in the session, after which a held position's
/// last price no longer counts as its price.
pub(super) const HELD_PRICE_STALE_SECS: u64 = 300;
/// How often the safety file is written while something is held, so the price
/// a restart reads back is at most this old.
const CHECKPOINT_WHILE_HELD_SECS: u64 = 60;
const SECS_PER_MINUTE: i64 = 60;
/// Continuous trading, [09:15, 15:30) IST: outside it silence is normal.
const PRICED_FROM_SECS_OF_DAY_IST: u32 = 9 * 3600 + 15 * 60;
const PRICED_UNTIL_SECS_OF_DAY_IST: u32 = 15 * 3600 + 30 * 60;

/// Counter: episodes in which a held position had no fresh price (local
/// `/metrics` only).
const HELD_PRICE_STALE_COUNTER: &str = "tv_order_runtime_held_price_stale_total";
/// Gauge: held positions with no fresh price right now (local only).
const HELD_PRICE_STALE_GAUGE: &str = "tv_order_runtime_held_prices_stale";
/// Counter of the local reconcile's differences, also raised by
/// `run_reconcile_cycle`.
pub(super) const RECONCILE_DIVERGENCE_COUNTER: &str = "tv_oms_local_reconcile_divergence_total";

/// Registers this file's series at 0, so "nothing happened" is a reading.
pub(super) fn register_metrics() {
    metrics::counter!(HELD_PRICE_STALE_COUNTER).increment(0);
    metrics::gauge!(HELD_PRICE_STALE_GAUGE).set(0.0);
    metrics::counter!(RECONCILE_DIVERGENCE_COUNTER).increment(0);
}

/// Whether prices are expected now: continuous trading on a trading day, or
/// the published Muhurat / special session (on a drill day not its break).
///
/// Mirrors `TradingCalendar::own_session_secs`: when a special session replaces
/// ordinary trading hours (holiday/weekend Muhurat, drill, or cut-short day),
/// gate solely on `special_window_in_force`; otherwise (ordinary day or
/// dual-session weekday with an extra pre-09:15 or evening Muhurat window)
/// evaluate regular `[09:15, 15:30)` OR `special_window_in_force` symmetrically.
/// O(1).
pub(super) fn prices_expected(
    calendar: &TradingCalendar,
    now_utc_secs: i64,
    secs_of_day: u32,
) -> bool {
    let ist_secs = now_utc_secs.saturating_add(i64::from(super::IST_UTC_OFFSET_SECONDS));
    let Some(date) = chrono::DateTime::from_timestamp(ist_secs, 0).map(|dt| dt.date_naive()) else {
        return false;
    };
    let in_special = calendar
        .special_window_in_force(date, secs_of_day)
        .is_some_and(|(start, end)| (start..end).contains(&secs_of_day));
    if calendar.own_session_secs(date).is_some() {
        return in_special;
    }
    let in_regular = calendar.is_trading_day(date)
        && (PRICED_FROM_SECS_OF_DAY_IST..PRICED_UNTIL_SECS_OF_DAY_IST).contains(&secs_of_day);
    in_regular || in_special
}

#[derive(Debug, Clone, Copy)]
struct Priced {
    /// Monotonic instant of the newest price (immune to NTP wall-clock jumps);
    /// `None` for a position restored after a restart and not priced since.
    at_mono: Option<Instant>,
    /// The minute whose profit line was already written.
    pnl_minute: i64,
}

/// See the module docs. One per runtime, cleared at the daily reset.
#[derive(Debug, Default)]
pub(super) struct HeldWatch {
    priced: HashMap<(u64, ExchangeSegment), Priced>,
    stale: usize,
    /// The count last logged and published ([`Self::refresh`]).
    shown: usize,
    books_disagree: bool,
    next_checkpoint: Option<Instant>,
}

impl HeldWatch {
    pub(super) fn clear(&mut self) {
        *self = Self::default();
        metrics::gauge!(HELD_PRICE_STALE_GAUGE).set(0.0);
    }

    /// A position read back from the safety file: its price is from before
    /// the restart, so new risk waits for a fresh one. Blocks at once; the
    /// next [`Self::refresh`] logs and publishes it.
    pub(super) fn note_restored(&mut self, key: (u64, ExchangeSegment)) {
        self.priced.insert(
            key,
            Priced {
                at_mono: None,
                pnl_minute: i64::MIN,
            },
        );
        self.stale = self.priced.len();
    }

    /// A price the risk engine accepted for a held position. Returns `true`
    /// for the first one of a minute (its profit line is due). One probe,
    /// O(1).
    pub(super) fn note_price(
        &mut self,
        key: (u64, ExchangeSegment),
        now_secs: i64,
        now_mono: Instant,
    ) -> bool {
        let minute = now_secs.div_euclid(SECS_PER_MINUTE);
        let p = self.priced.entry(key).or_insert(Priced {
            at_mono: None,
            pnl_minute: i64::MIN,
        });
        p.at_mono = Some(now_mono);
        let first = p.pnl_minute != minute;
        p.pnl_minute = minute;
        first
    }

    /// The local reconcile's verdict.
    pub(super) fn set_books_disagree(&mut self, disagree: bool) {
        if self.books_disagree && !disagree {
            info!("order runtime: the position books agree again; new paper entries are allowed");
        }
        self.books_disagree = disagree;
    }

    /// Why orders that add risk must be refused now, or `None`. O(1).
    pub(super) fn entry_block(&self) -> Option<RiskBreach> {
        if self.stale > 0 {
            Some(RiskBreach::HeldPriceStale)
        } else if self.books_disagree {
            Some(RiskBreach::BooksDisagree)
        } else {
            None
        }
    }

    /// Counts the held positions with no fresh price. Outside the session
    /// silence is normal, so each clock restarts there; a restored position
    /// stays unpriced until a price comes. O(open), O(1) while flat.
    pub(super) fn refresh(&mut self, risk: &RiskEngine, now_mono: Instant, in_session: bool) {
        if risk.open_position_count() == 0 {
            self.priced.clear();
            self.stale = 0;
        } else {
            self.priced
                .retain(|&(sid, seg), _| risk.net_lots_for_in_segment(sid, seg) != 0);
            let stale_limit = Duration::from_secs(HELD_PRICE_STALE_SECS);
            let mut stale = 0;
            for key in risk.open_position_keys() {
                let p = self.priced.entry(key).or_insert(Priced {
                    at_mono: Some(now_mono),
                    pnl_minute: i64::MIN,
                });
                match p.at_mono {
                    None => stale += 1,
                    Some(at) if in_session => {
                        if now_mono.saturating_duration_since(at) >= stale_limit {
                            stale += 1;
                        }
                    }
                    Some(_) => p.at_mono = Some(now_mono),
                }
            }
            self.stale = stale;
        }
        let before = std::mem::replace(&mut self.shown, self.stale);
        if self.stale == before {
            return;
        }
        let shown = f64::from(u32::try_from(self.stale).unwrap_or(u32::MAX));
        metrics::gauge!(HELD_PRICE_STALE_GAUGE).set(shown);
        if before == 0 {
            metrics::counter!(HELD_PRICE_STALE_COUNTER).increment(1);
            warn!(
                code = ErrorCode::RiskGapPositionPnl.code_str(),
                source = "held_price_stale",
                stale = self.stale,
                open = risk.open_position_count(),
                "RISK-GAP-02: a held paper position has no fresh price, so its loss is not \
                 measured; new paper entries are refused until it is priced (exits still go out)"
            );
        } else if self.stale == 0 {
            info!("order runtime: every held position is priced again");
        }
    }

    /// Whether the safety file is due a write for its prices: once a minute
    /// while something is held. Monotonic, immune to NTP jumps. O(1).
    pub(super) fn checkpoint_due(&mut self, holding: bool, now_mono: Instant) -> bool {
        if !holding || self.next_checkpoint.is_some_and(|next| now_mono < next) {
            return false;
        }
        self.next_checkpoint =
            now_mono.checked_add(Duration::from_secs(CHECKPOINT_WHILE_HELD_SECS));
        true
    }
}

/// The daily reset, after [`record_book_before_reset`] wrote down what it is
/// about to forget.
pub(super) fn reset_day(
    risk: &mut RiskEngine,
    oms: &mut OrderManagementSystem,
    book: &mut BookState,
    self_test: &mut SelfTestState,
    ctx: &RuntimeCtx,
) {
    day_audit::note_day_end(ctx, risk, oms.is_dry_run());
    record_book_before_reset(risk, book, ctx);
    super::perform_daily_reset(risk, oms, book, self_test, &ctx.marks_wanted);
}

/// One coded warning, one profit line and one `square_off` row per paper
/// position still open, and one Reject row per exit still waiting. The
/// position is NOT sold: the row says what it was worth when the book was
/// wiped. O(open + waiting), once a day.
fn record_book_before_reset(risk: &RiskEngine, book: &mut BookState, ctx: &RuntimeCtx) {
    let now_ns = crate::live_fill::wall_ist_ns();
    let mut order_rows = Vec::new();
    for (i, (security_id, segment)) in risk.open_position_keys().enumerate() {
        let Some(pos) = risk.position_in_segment(security_id, segment) else {
            continue;
        };
        let mark = risk.last_mark_in_segment(security_id, segment);
        if let Some(m) = mark {
            emit_leg_pnl(
                ctx.leg_pnl_tx.as_ref(),
                risk,
                security_id,
                segment.binary_code(),
                LegPnlKind::Mark,
                m,
            );
        }
        // `SquareOffArm::before_daily_reset` just wrote the row of a position
        // its plan owns: one position, one `square_off` row.
        if !square_off_arm::owns(ctx.square_off.as_ref(), (security_id, segment)) {
            let seq = i32::try_from(i).unwrap_or(i32::MAX);
            let key = (security_id, segment);
            order_rows.extend(record_cleared_position(ctx, key, pos, mark, now_ns, seq));
        }
    }
    day_audit::send_orders(ctx, order_rows);
    live_fill_arm::refuse_waiting_exits(book, ctx, "daily_reset");
}

/// The coded warning and the `square_off` row of one position a daily reset
/// clears. Returns the `order_audit` row to write instead when the live paper
/// chain's events took none.
#[must_use]
fn record_cleared_position(
    ctx: &RuntimeCtx,
    (security_id, segment): (u64, ExchangeSegment),
    pos: &PositionInfo,
    mark: Option<f64>,
    now_ns: i64,
    seq: i32,
) -> Option<OrderAuditRow> {
    warn!(
        code = ErrorCode::RiskGapPositionPnl.code_str(),
        source = "open_position_at_daily_reset",
        security_id,
        segment = segment.as_str(),
        net_lots = pos.net_lots,
        lot_size = pos.lot_size,
        avg_entry_price = pos.avg_entry_price,
        last_price = ?mark,
        open_pnl = ?mark.map(|m| pos.unrealized_at(m)),
        "RISK-GAP-02: a paper position was still open at the daily reset; its book entry \
         is cleared without a sale (paper only, no broker order)"
    );
    let key = (security_id, segment);
    if let Some(tx) = ctx.live_fill_events.as_ref() {
        if tx
            .try_send(square_off_row(key, pos, mark, now_ns, seq))
            .is_ok()
        {
            return None;
        }
        crate::live_fill::event_loss::note_event_row_dropped("daily_reset_event_channel");
    }
    Some(day_audit::cleared_row(key, pos, mark))
}

/// Why and at what profit a daily reset cleared a position.
pub(super) fn cleared_reason(pos: &PositionInfo, mark: Option<f64>) -> String {
    match mark {
        Some(m) => format!("daily_reset;not_sold;open_pnl={:.2}", pos.unrealized_at(m)),
        None => "daily_reset;not_sold;never_priced".to_owned(),
    }
}

/// The open positions of a safety file from before a daily reset this start
/// missed: the boot does not restore them, so without a record they vanish.
/// Empty when they are restored or the file is unusable. O(positions).
pub(super) fn positions_reset_while_off(
    loaded: &SafetyLoadOutcome,
    current_epoch: i64,
) -> Vec<PositionSnapshotEntry> {
    match loaded {
        SafetyLoadOutcome::Loaded(snap) if snap.reset_epoch < current_epoch => snap
            .risk
            .positions
            .iter()
            .filter(|p| p.info.net_lots != 0)
            .cloned()
            .collect(),
        _ => Vec::new(),
    }
}

/// Writes down what [`positions_reset_while_off`] found, as the reset itself
/// would have. The row's time is this start. Cold, once per boot.
pub(super) fn record_reset_while_off(cleared: &[PositionSnapshotEntry], ctx: &RuntimeCtx) {
    let now_ns = crate::live_fill::wall_ist_ns();
    let mut order_rows = Vec::new();
    for (i, p) in cleared.iter().enumerate() {
        let mark = p.mark_price.filter(|m| m.is_finite() && *m > 0.0);
        let seq = i32::try_from(i).unwrap_or(i32::MAX);
        let key = (p.security_id, p.exchange_segment);
        order_rows.extend(record_cleared_position(
            ctx, key, &p.info, mark, now_ns, seq,
        ));
    }
    day_audit::send_orders(ctx, order_rows);
}

/// The `square_off` row of a position the daily reset clears. It belongs to
/// no signal, so its `signal_id` is the reset instant plus `seq`: one id per
/// position, or the dashboard's "last step per signal" shows only one of them.
/// Pure.
fn square_off_row(
    (security_id, segment): (u64, ExchangeSegment),
    pos: &PositionInfo,
    mark: Option<f64>,
    now_ist_ns: i64,
    seq: i32,
) -> LiveOrderEvent {
    let id = i64::try_from(security_id).unwrap_or(i64::MAX);
    let seg = tickvault_common::segment::segment_code_to_str(segment.binary_code());
    let symbol = tickvault_storage::candle_contract_labels::candle_contract_labels()
        .get(&(id, seg))
        .map_or_else(
            || LIVE_ORDER_EVENTS_SYMBOL_NA.to_owned(),
            |name| name.to_string(),
        );
    let paise = |rupees: f64| rupees_to_paise(rupees).ok().filter(|p| *p >= 0);
    LiveOrderEvent {
        ts_ist_nanos: now_ist_ns,
        event: LiveOrderEventKind::SquareOff,
        signal_id: now_ist_ns.max(0).saturating_add(i64::from(seq)),
        seq,
        feed: LIVE_ORDER_EVENTS_FEED_DHAN,
        mode: LiveOrderMode::Paper,
        recipe: LIVE_ORDER_EVENTS_SYMBOL_NA.to_owned(),
        recipe_version: 0,
        security_id: id,
        segment,
        symbol,
        // The side that would close it.
        side: if pos.net_lots > 0 {
            LiveOrderSide::Sell
        } else {
            LiveOrderSide::Buy
        },
        qty: i64::from(pos.net_lots.unsigned_abs()).saturating_mul(i64::from(pos.lot_size.max(1))),
        slot_paise: 0,
        candle_start_ist_nanos: None,
        candle_end_ist_nanos: None,
        last_tick_exchange_ist_nanos: None,
        last_tick_receipt_ist_nanos: None,
        close_by: None,
        decision_ist_nanos: None,
        best_bid_paise: None,
        best_bid_qty: None,
        best_ask_paise: None,
        best_ask_qty: None,
        ltp_paise: mark.and_then(paise),
        second_volume: None,
        limit_paise: None,
        limit_bound: None,
        queue_wait_us: None,
        feed_lag_us: None,
        api_rtt_us: None,
        order_id: None,
        exchange_order_ist_nanos: None,
        exchange_trade_ist_nanos: None,
        fill_qty: None,
        fill_price_paise: None,
        avg_price_paise: paise(pos.avg_entry_price),
        remainder_qty: None,
        model_price_paise: None,
        worse_than_model: None,
        reason: Some(cleared_reason(pos, mark)),
        charges_paise: None,
        tick_paise: None,
        lot_size: Some(i64::from(pos.lot_size.max(1))),
        participation_bps: None,
        max_fill_seconds: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::order_runtime::tests::{make_ctx, make_oms};

    const SEG: ExchangeSegment = ExchangeSegment::NseFno;

    fn risk() -> RiskEngine {
        RiskEngine::new(2.0, 100, 1_000_000.0)
    }

    #[test]
    fn test_refresh_blocks_new_risk_after_the_price_goes_quiet_and_clears_on_a_price() {
        let mut r = risk();
        let mut w = HeldWatch::default();
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        w.refresh(&r, at(0), true);
        assert_eq!(w.entry_block(), None, "nothing held");
        r.record_fill_in_segment(7, SEG, 1, 100.0, 75);
        w.refresh(&r, at(0), true);
        assert_eq!(w.entry_block(), None, "just bought");
        w.refresh(&r, at(HELD_PRICE_STALE_SECS - 1), true);
        assert_eq!(w.entry_block(), None);
        w.refresh(&r, at(HELD_PRICE_STALE_SECS), true);
        assert_eq!(w.entry_block(), Some(RiskBreach::HeldPriceStale));
        w.note_price((7, SEG), 1_000, at(HELD_PRICE_STALE_SECS));
        w.refresh(&r, at(HELD_PRICE_STALE_SECS + 1), true);
        assert_eq!(w.entry_block(), None);
        // Outside the session silence is normal and the clock restarts.
        w.refresh(&r, at(HELD_PRICE_STALE_SECS + 10_000), false);
        w.refresh(&r, at(HELD_PRICE_STALE_SECS + 10_001), true);
        assert_eq!(w.entry_block(), None);
        // Sold: nothing is watched any more.
        r.record_fill_in_segment(7, SEG, -1, 100.0, 75);
        w.refresh(&r, at(HELD_PRICE_STALE_SECS + 99_999), true);
        assert_eq!(w.entry_block(), None);
        assert!(w.priced.is_empty());
    }

    #[test]
    fn test_note_restored_blocks_until_priced_even_outside_the_session() {
        let mut r = risk();
        r.record_fill_in_segment(7, SEG, 1, 100.0, 75);
        let mut w = HeldWatch::default();
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        w.note_restored((7, SEG));
        assert_eq!(w.entry_block(), Some(RiskBreach::HeldPriceStale));
        assert_eq!(w.shown, 0, "not logged yet");
        w.refresh(&r, at(0), false);
        assert_eq!(w.shown, 1, "the first look logs and publishes it");
        w.refresh(&r, at(1), true);
        assert_eq!(w.entry_block(), Some(RiskBreach::HeldPriceStale));
        w.note_price((7, SEG), 1_002, at(2));
        w.refresh(&r, at(3), true);
        assert_eq!(w.entry_block(), None);
    }

    #[test]
    fn test_note_price_is_due_once_a_minute_and_checkpoint_due_once_a_minute_while_holding() {
        let mut w = HeldWatch::default();
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        assert!(w.note_price((7, SEG), 120, at(0)));
        assert!(!w.note_price((7, SEG), 179, at(59)));
        assert!(w.note_price((8, SEG), 179, at(59)), "per instrument");
        assert!(w.note_price((7, SEG), 180, at(60)));
        assert!(!w.checkpoint_due(false, at(0)));
        assert!(w.checkpoint_due(true, at(0)));
        assert!(!w.checkpoint_due(true, at(CHECKPOINT_WHILE_HELD_SECS - 1)));
        assert!(w.checkpoint_due(true, at(CHECKPOINT_WHILE_HELD_SECS)));
    }

    #[test]
    fn test_set_books_disagree_blocks_until_they_agree() {
        let mut w = HeldWatch::default();
        w.set_books_disagree(true);
        assert_eq!(w.entry_block(), Some(RiskBreach::BooksDisagree));
        w.set_books_disagree(false);
        assert_eq!(w.entry_block(), None);
        w.set_books_disagree(true);
        w.clear();
        assert_eq!(w.entry_block(), None);
        register_metrics();
    }

    /// Books that disagree refuse new risk until a later check agrees.
    #[tokio::test]
    async fn test_regression_a_failed_reconcile_blocks_new_risk_until_it_agrees() {
        let mut oms = make_oms();
        let r = risk();
        let mut book = BookState::new();
        book.mirror.insert((7, SEG), 3);
        super::super::run_reconcile_cycle(&mut oms, &r, &mut book).await;
        assert_eq!(book.held.entry_block(), Some(RiskBreach::BooksDisagree));
        book.mirror.clear();
        super::super::run_reconcile_cycle(&mut oms, &r, &mut book).await;
        assert_eq!(book.held.entry_block(), None);
    }

    #[test]
    fn test_prices_expected_only_in_continuous_trading() {
        let ctx = make_ctx();
        // Mon 2026-11-02, a trading day: 00:00 IST in UTC seconds.
        let midnight = chrono::NaiveDate::from_ymd_opt(2026, 11, 2)
            .and_then(|d| d.and_hms_opt(0, 0, 0))
            .map(|d| d.and_utc().timestamp() - i64::from(super::super::IST_UTC_OFFSET_SECONDS))
            .expect("valid date");
        let at = |sod: u32| prices_expected(&ctx.calendar, midnight + i64::from(sod), sod);
        assert!(!at(PRICED_FROM_SECS_OF_DAY_IST - 1));
        assert!(at(PRICED_FROM_SECS_OF_DAY_IST));
        assert!(at(PRICED_UNTIL_SECS_OF_DAY_IST - 1));
        assert!(!at(PRICED_UNTIL_SECS_OF_DAY_IST));
        // The Sunday before.
        let sunday = midnight - 86_400;
        assert!(!prices_expected(&ctx.calendar, sunday + 36_000, 36_000));
    }

    /// The 90 minute break of a drill Saturday is quiet by plan: a position
    /// held through it must not read as one whose price went missing.
    #[test]
    fn test_prices_expected_not_in_the_break_of_a_drill_day() {
        use tickvault_common::config::{MuhuratTradingEntry, TradingConfig};
        use tickvault_common::special_days::{
            SpecialDayEntry, SpecialDayKind, SpecialSessionsConfig,
        };
        let trading = TradingConfig {
            market_open_time: "09:00:00".to_owned(),
            market_close_time: "15:30:00".to_owned(),
            order_cutoff_time: "15:29:00".to_owned(),
            data_collection_start: "09:00:00".to_owned(),
            data_collection_end: "15:30:00".to_owned(),
            timezone: "Asia/Kolkata".to_owned(),
            max_orders_per_second: 10,
            nse_holidays: vec![],
            muhurat_trading_dates: vec![MuhuratTradingEntry {
                date: "2026-05-16".to_owned(),
                name: "Drill".to_owned(),
                session_start_ist: "09:15".to_owned(),
                session_end_ist: "12:30".to_owned(),
            }],
            nse_mock_trading_dates: vec![],
        };
        let special = SpecialSessionsConfig {
            days: vec![SpecialDayEntry {
                date: "2026-05-16".to_owned(),
                kind: SpecialDayKind::Drill,
                circular: "NSE/TEST".to_owned(),
                break_start_ist: "10:00".to_owned(),
                break_end_ist: "11:30".to_owned(),
            }],
            ..SpecialSessionsConfig::default()
        };
        let calendar = TradingCalendar::from_config(&trading)
            .and_then(|c| c.with_special_days(&special))
            .expect("calendar");
        let midnight = chrono::NaiveDate::from_ymd_opt(2026, 5, 16)
            .and_then(|d| d.and_hms_opt(0, 0, 0))
            .map(|d| d.and_utc().timestamp() - i64::from(super::super::IST_UTC_OFFSET_SECONDS))
            .expect("valid date");
        let at = |sod: u32| prices_expected(&calendar, midnight + i64::from(sod), sod);
        assert!(at(35_999));
        assert!(!at(36_600), "ten minutes into the break");
        assert!(at(41_400));
        assert!(!at(45_000));
    }

    /// The reset writes one `square_off` row per open position, with its last
    /// price and profit, before the book is wiped.
    #[tokio::test]
    async fn test_regression_reset_day_writes_down_every_open_position() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let (pnl_tx, mut pnl_rx) = tokio::sync::mpsc::channel(8);
        let mut ctx = make_ctx();
        ctx.live_fill_events = Some(tx);
        ctx.leg_pnl_tx = Some(pnl_tx);
        let mut r = risk();
        r.record_fill_in_segment(7, SEG, 2, 100.0, 75);
        r.update_market_price_in_segment(7, SEG, 90.0);
        r.record_fill_in_segment(8, SEG, -1, 50.0, 75);
        let mut oms = make_oms();
        let mut book = BookState::new();
        let mut self_test = SelfTestState::new();
        reset_day(&mut r, &mut oms, &mut book, &mut self_test, &ctx);
        assert_eq!(r.open_position_count(), 0, "the book is wiped");

        let mut rows = Vec::new();
        while let Ok(row) = rx.try_recv() {
            assert_eq!(row.event, LiveOrderEventKind::SquareOff);
            rows.push(row);
        }
        rows.sort_by_key(|r| r.security_id);
        assert_eq!(rows.len(), 2);
        assert_ne!(rows[0].seq, rows[1].seq);
        // The dashboard keeps the last row of each signal id: a shared id hid
        // every held position but one.
        assert_ne!(rows[0].signal_id, rows[1].signal_id);
        assert_eq!((rows[0].security_id, rows[0].qty), (7, 150));
        assert_eq!(rows[0].side, LiveOrderSide::Sell);
        assert_eq!(rows[0].ltp_paise, Some(9_000));
        assert_eq!(rows[0].avg_price_paise, Some(10_000));
        assert_eq!(
            rows[0].reason.as_deref(),
            Some("daily_reset;not_sold;open_pnl=-1500.00")
        );
        assert_eq!(rows[1].side, LiveOrderSide::Buy);
        assert_eq!(
            rows[1].reason.as_deref(),
            Some("daily_reset;not_sold;never_priced")
        );
        let line = pnl_rx.try_recv().expect("one profit line, the priced leg");
        assert_eq!((line.sid, line.mark_price), (7, 90.0));
        assert!(pnl_rx.try_recv().is_err());
    }

    /// The app was off over the daily reset (a crash at 15:50, back the next
    /// morning): the start does not restore the position, so it writes it
    /// down instead of letting it vanish.
    #[tokio::test]
    async fn test_regression_record_reset_while_off_writes_what_positions_reset_while_off_finds() {
        use tickvault_trading::safety_state::{SAFETY_STATE_SCHEMA_VERSION, TradingSafetyState};
        let mut r = risk();
        r.record_fill_in_segment(7, SEG, 2, 100.0, 75);
        r.update_market_price_in_segment(7, SEG, 90.0);
        r.record_fill_in_segment(8, SEG, 1, 50.0, 75);
        r.record_fill_in_segment(8, SEG, -1, 50.0, 75);
        let loaded = SafetyLoadOutcome::Loaded(Box::new(TradingSafetyState {
            schema_version: SAFETY_STATE_SCHEMA_VERSION,
            ist_day_ordinal: 20_000,
            reset_epoch: 20_000,
            saved_at_epoch_secs: 0,
            risk: r.snapshot_safety_state(),
            oms: make_oms().snapshot_safety_state(),
        }));
        // Same day, or a clock a little behind: restored, so nothing is lost.
        for epoch in [19_999, 20_000] {
            assert!(positions_reset_while_off(&loaded, epoch).is_empty());
        }
        assert!(positions_reset_while_off(&SafetyLoadOutcome::Absent, 20_001).is_empty());

        let cleared = positions_reset_while_off(&loaded, 20_001);
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let mut ctx = make_ctx();
        ctx.live_fill_events = Some(tx);
        record_reset_while_off(&cleared, &ctx);
        let row = rx.try_recv().expect("the open position");
        assert_eq!(row.event, LiveOrderEventKind::SquareOff);
        assert_eq!((row.security_id, row.qty), (7, 150));
        assert_eq!(
            row.reason.as_deref(),
            Some("daily_reset;not_sold;open_pnl=-1500.00")
        );
        assert!(rx.try_recv().is_err(), "a flat one is not written");
    }
}
