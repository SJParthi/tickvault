//! The `live_order_events` rows of one paper order after the chain hands it
//! off (plan item LF-8): Sent, Ack, Fill, then Cancel or Reject.
//!
//! Lifted out of the order runtime's arm (`order_runtime_live_fill::execute`)
//! so the runtime and the offline replay (`live_fill::replay`) build the same
//! rows from the same [`PaperExecution`]. Pure: the caller passes the
//! timestamp (the runtime its wall clock at each step, the replay its virtual
//! clock), the order id and the round-trip time, so a replay of the same input
//! gives the same bytes.
//!
//! # Complexity
//!
//! Cold: per paper order, never per tick. Each row is one clone of the
//! signal's template (its text fields allocate); [`execution_rows`] writes at
//! most four rows. O(1).

use tickvault_storage::live_order_events_persistence::{LiveOrderEvent, LiveOrderEventKind};
use tickvault_trading::brutex_host::engine::Side;
use tickvault_trading::brutex_host::worst_fill::{fill_is_worse_than_model, rupees_to_paise};

use super::chain::{PaperExecution, PositionReport, paise_to_rupees};

/// One row from the signal's template: `kind`, the next `seq` (then moved
/// on), stamped at `ts_ist_nanos`. The caller fills the step's own fields.
/// O(1) plus one clone.
#[must_use]
pub fn order_row(
    base: &LiveOrderEvent,
    ts_ist_nanos: i64,
    kind: LiveOrderEventKind,
    seq: &mut i32,
) -> LiveOrderEvent {
    let mut row = base.clone();
    row.ts_ist_nanos = ts_ist_nanos;
    row.event = kind;
    row.seq = *seq;
    *seq = seq.saturating_add(1);
    row
}

/// The Sent row's own fields. O(1).
pub fn fill_sent(row: &mut LiveOrderEvent, order_id: &str, api_rtt_us: Option<i64>) {
    row.order_id = Some(order_id.to_owned());
    row.api_rtt_us = api_rtt_us;
}

/// Microseconds from the chain's hand-off of an order (its fill window has
/// ended; the template's stamp) to the instant the runtime sent it. Negative
/// when the wall clock stepped back between the two (the report counts those
/// apart). The runtime only: the replay's virtual clock has no such delay.
/// O(1).
#[must_use]
pub const fn hand_off_wait_us(handed_off_ist_ns: i64, sent_ist_ns: i64) -> i64 {
    sent_ist_ns.saturating_sub(handed_off_ist_ns) / 1_000
}

/// The Ack row's own fields. O(1).
pub fn fill_ack(row: &mut LiveOrderEvent, order_id: &str) {
    row.order_id = Some(order_id.to_owned());
}

/// The Fill row's own fields: `filled` shares at the model's price, which IS
/// the paper fill, so it is worse than the model only for an exit sent late
/// ([`price_late_exit`]). O(1).
pub fn fill_fill(row: &mut LiveOrderEvent, order_id: &str, x: &PaperExecution, filled: i64) {
    row.order_id = Some(order_id.to_owned());
    row.fill_qty = Some(filled);
    row.fill_price_paise = x.avg_price_paise;
    row.avg_price_paise = x.avg_price_paise;
    row.remainder_qty = Some(x.qty.saturating_sub(filled));
    row.worse_than_model = Some(match (x.avg_price_paise, x.base.model_price_paise) {
        (Some(fill), Some(model)) => fill_is_worse_than_model(x.side, fill, model),
        _ => false,
    });
}

/// The Cancel row's own fields. O(1).
pub fn fill_cancel(row: &mut LiveOrderEvent, order_id: &str, remainder: i64, reason: String) {
    row.order_id = Some(order_id.to_owned());
    row.remainder_qty = Some(remainder);
    row.reason = Some(reason);
}

/// A Reject row's own fields: the whole order left unfilled. O(1).
pub fn fill_reject(row: &mut LiveOrderEvent, x: &PaperExecution, reason: String) {
    row.remainder_qty = Some(x.qty.max(0));
    row.reason = Some(reason);
}

/// The reason on the Cancel of a remainder: nothing filled, or a part. O(1).
#[must_use]
pub const fn remainder_reason(filled: i64) -> &'static str {
    if filled == 0 {
        "no_fill_in_window"
    } else {
        "remainder_after_window"
    }
}

/// A Reject row for `x` at `ts`. O(1) plus one clone.
#[must_use]
pub fn reject_row(x: &PaperExecution, ts: i64, reason: String, seq: &mut i32) -> LiveOrderEvent {
    let mut row = order_row(&x.base, ts, LiveOrderEventKind::Reject, seq);
    fill_reject(&mut row, x, reason);
    row
}

/// `HH:MM:SS` of a second of the day, for a row's reason. O(1).
#[must_use]
pub fn sod_text(sod: i64) -> String {
    format!(
        "{:02}:{:02}:{:02}",
        sod.div_euclid(3_600),
        sod.div_euclid(60).rem_euclid(60),
        sod.rem_euclid(60)
    )
}

/// What happened to a placed paper order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaperOutcome {
    /// The dry-run OMS id (`PAPER-n`).
    pub order_id: String,
    /// Place round trip, µs; `None` where none was timed (the replay).
    pub api_rtt_us: Option<i64>,
    /// Shares booked (0 when nothing filled).
    pub filled: i64,
    /// For a remainder: `Ok(cancel reason)`, or `Err(reject reason)` when it
    /// could not be closed. Ignored when the order filled whole.
    pub closed: Result<String, String>,
}

/// The rows of a placed paper order, in the runtime's order: Sent, Ack, a
/// Fill when something filled, then a Cancel (or Reject) when a remainder was
/// left. All stamped at `out_ts_ist_ns`. O(1): at most four rows.
pub fn execution_rows(
    x: &PaperExecution,
    out_ts_ist_ns: i64,
    outcome: &PaperOutcome,
    seq: &mut i32,
    out: &mut Vec<LiveOrderEvent>,
) {
    let id = outcome.order_id.as_str();
    let mut sent = order_row(&x.base, out_ts_ist_ns, LiveOrderEventKind::Sent, seq);
    fill_sent(&mut sent, id, outcome.api_rtt_us);
    out.push(sent);
    let mut ack = order_row(&x.base, out_ts_ist_ns, LiveOrderEventKind::Ack, seq);
    fill_ack(&mut ack, id);
    out.push(ack);
    if outcome.filled > 0 {
        let mut fill = order_row(&x.base, out_ts_ist_ns, LiveOrderEventKind::Fill, seq);
        fill_fill(&mut fill, id, x, outcome.filled);
        out.push(fill);
    }
    if outcome.filled < x.qty {
        let remainder = x.qty.saturating_sub(outcome.filled);
        match &outcome.closed {
            Ok(reason) => {
                let mut cancel = order_row(&x.base, out_ts_ist_ns, LiveOrderEventKind::Cancel, seq);
                fill_cancel(&mut cancel, id, remainder, reason.clone());
                out.push(cancel);
            }
            Err(reason) => out.push(reject_row(x, out_ts_ist_ns, reason.clone(), seq)),
        }
    }
}

/// An exit sized to the opposite-signed paper position held (`held_lots`,
/// signed): `None` when nothing is held on the side it would close, else the
/// execution with its order, fill and row quantities cut to the position.
/// Cold, one clone per exit.
#[must_use]
pub fn clamp_exit(held_lots: i32, x: &PaperExecution) -> Option<PaperExecution> {
    let can_lots = match x.side {
        Side::Sell if held_lots > 0 => i64::from(held_lots),
        Side::Buy if held_lots < 0 => i64::from(held_lots).saturating_neg(),
        _ => 0,
    };
    if can_lots == 0 {
        return None;
    }
    let can = can_lots.saturating_mul(i64::from(x.lot_size.max(1)));
    let mut c = x.clone();
    c.qty = c.qty.min(can);
    c.filled_qty = c.filled_qty.min(c.qty);
    c.base.qty = c.qty;
    Some(c)
}

/// An exit sent this long after the chain handed it over is late.
pub const LATE_EXIT_AFTER_US: i64 = 5_000_000;

/// `x` as it is booked when it goes out at `now_ist_ns` more than
/// [`LATE_EXIT_AFTER_US`] after the chain handed it over (owner, 2026-12-25,
/// Quote 69 row 13; paper only): at the worse of its own price and `newest`,
/// the last price seen of the instrument, never a better one, with the wait
/// and its first price on every row from Sent on. The LIMIT follows a worse
/// price, as a fresh order's would. `None` for an entry, an exit in time, and
/// one that filled nothing. Cold, one clone per late exit.
///
/// Honest limit: the wait is read off the wall clock, as the Sent row's
/// `queue_wait_us` is, so a clock stepped back hides a wait.
#[must_use]
pub fn price_late_exit(
    x: &PaperExecution,
    newest: Option<f64>,
    now_ist_ns: i64,
) -> Option<PaperExecution> {
    let wait_us = hand_off_wait_us(x.base.ts_ist_nanos, now_ist_ns);
    if !x.exit || x.filled_qty <= 0 || wait_us <= LATE_EXIT_AFTER_US {
        return None;
    }
    let first = x.avg_price_paise?;
    let mut late = x.clone();
    if let Some(now_paise) = newest.and_then(|p| rupees_to_paise(p).ok())
        && fill_is_worse_than_model(x.side, now_paise, first)
    {
        let price = paise_to_rupees(now_paise);
        late.avg_price = price;
        late.avg_price_paise = Some(now_paise);
        late.limit_price = match x.side {
            Side::Buy => x.limit_price.max(price),
            Side::Sell => x.limit_price.min(price),
        };
        late.base.limit_paise = x.base.limit_paise.map(|l| match x.side {
            Side::Buy => l.max(now_paise),
            Side::Sell => l.min(now_paise),
        });
    }
    let note = format!(
        "{}={};{}={first}",
        super::LATE_EXIT_WAIT_KEY,
        wait_us / 1_000_000,
        super::LATE_EXIT_FIRST_PRICE_KEY,
    );
    late.base.reason = Some(match x.base.reason.as_deref() {
        Some(r) if !r.is_empty() => format!("{r};{note}"),
        _ => note,
    });
    Some(late)
}

/// The report sent back to the chain once the runtime has booked (or
/// refused, or given up) Execute `x` and holds `net_lots` of its instrument
/// (LF-9 finding 2). `x` is the Execute as the chain sent it (before any exit
/// clamp), so the chain takes back exactly the shares it counted. O(1).
#[must_use]
pub fn position_report(x: &PaperExecution, net_lots: i32) -> PositionReport {
    let filled = x.filled_qty.max(0);
    PositionReport {
        signal_id: Some(x.base.signal_id),
        security_id: x.security_id,
        segment: x.segment.binary_code(),
        expected_shares: match x.side {
            Side::Buy => filled,
            Side::Sell => filled.saturating_neg(),
        },
        runtime_net_shares: i64::from(net_lots).saturating_mul(i64::from(x.lot_size.max(1))),
        runtime_before_shares: None,
        booked_avg_paise: x.avg_price_paise,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live_fill::test_support;
    use tickvault_common::types::ExchangeSegment;

    #[test]
    fn test_sod_text() {
        assert_eq!(sod_text(0), "00:00:00");
        assert_eq!(sod_text(54_600), "15:10:00");
        assert_eq!(sod_text(86_399), "23:59:59");
    }

    fn execution(qty: i64, filled: i64, exit: bool) -> PaperExecution {
        let mut base = test_support::event();
        base.qty = qty;
        PaperExecution {
            base,
            next_seq: 2,
            security_id: 1,
            segment: ExchangeSegment::NseEquity,
            side: Side::Sell,
            qty,
            lot_size: 10,
            limit_price: 99.5,
            filled_qty: filled,
            avg_price: 100.0,
            avg_price_paise: Some(10_000),
            exit,
        }
    }

    /// Quote 69 row 13: only an exit more than 5 s late moves, only to a
    /// worse price, for a sell and for a buy, and its rows say so.
    #[test]
    fn test_price_late_exit_takes_the_worse_price_only_after_five_seconds() {
        let handed = 1_000 * 1_000_000_000;
        let late = handed + 2_400 * 1_000_000_000;
        let mut x = execution(20, 20, true);
        x.base.ts_ist_nanos = handed;
        x.base.model_price_paise = Some(10_000);
        x.base.limit_paise = Some(9_950);
        assert!(price_late_exit(&x, Some(60.0), handed + 5_000_000_000).is_none());
        let sold = price_late_exit(&x, Some(60.0), late).expect("late");
        assert_eq!((sold.avg_price, sold.avg_price_paise), (60.0, Some(6_000)));
        assert_eq!(
            (sold.limit_price, sold.base.limit_paise),
            (60.0, Some(6_000))
        );
        assert_eq!(
            sold.base.reason.as_deref(),
            Some("late_exit_wait_s=2400;first_price_paise=10000")
        );
        let mut row = x.base.clone();
        fill_fill(&mut row, "PAPER-1", &sold, 20);
        assert_eq!(row.worse_than_model, Some(true));
        fill_fill(&mut row, "PAPER-1", &x, 20);
        assert_eq!(row.worse_than_model, Some(false));
        // A better price, or none at all: the first price stays, noted.
        for newest in [Some(140.0), Some(100.0), Some(f64::NAN), None] {
            let y = price_late_exit(&x, newest, late).expect("late");
            assert_eq!((y.avg_price, y.limit_price), (100.0, 99.5), "{newest:?}");
            assert!(y.base.reason.is_some());
        }
        // A buy that closes a short pays the higher price.
        x.side = Side::Buy;
        x.limit_price = 101.0;
        x.base.limit_paise = Some(10_100);
        x.base.reason = Some("late_fill_ticks=2".to_owned());
        assert_eq!(
            price_late_exit(&x, Some(60.0), late)
                .expect("late")
                .avg_price,
            100.0
        );
        let bought = price_late_exit(&x, Some(140.0), late).expect("late");
        assert_eq!((bought.avg_price, bought.limit_price), (140.0, 140.0));
        assert_eq!(
            bought.base.reason.as_deref(),
            Some("late_fill_ticks=2;late_exit_wait_s=2400;first_price_paise=10000")
        );
        // Nothing filled, or an entry: never touched.
        x.filled_qty = 0;
        assert!(price_late_exit(&x, Some(140.0), late).is_none());
        x.filled_qty = 20;
        x.exit = false;
        assert!(price_late_exit(&x, Some(140.0), late).is_none());
    }

    /// The rows the runtime's `emit` closures wrote before 2026-11-12, kept as
    /// the oracle (the wall clock replaced by `ts`).
    fn previous_emit_rows(
        x: &PaperExecution,
        ts: i64,
        order_id: &str,
        rtt: Option<i64>,
        filled: i64,
        closed: &Result<String, String>,
    ) -> Vec<LiveOrderEvent> {
        let mut seq = x.next_seq;
        let mut out = Vec::new();
        let mut emit = |kind, f: &dyn Fn(&mut LiveOrderEvent), seq: &mut i32| {
            let mut row = x.base.clone();
            row.ts_ist_nanos = ts;
            row.event = kind;
            row.seq = *seq;
            *seq = seq.saturating_add(1);
            f(&mut row);
            out.push(row);
        };
        emit(
            LiveOrderEventKind::Sent,
            &|r| {
                r.order_id = Some(order_id.to_owned());
                r.api_rtt_us = rtt;
            },
            &mut seq,
        );
        emit(
            LiveOrderEventKind::Ack,
            &|r| r.order_id = Some(order_id.to_owned()),
            &mut seq,
        );
        if filled > 0 {
            emit(
                LiveOrderEventKind::Fill,
                &|r| {
                    r.order_id = Some(order_id.to_owned());
                    r.fill_qty = Some(filled);
                    r.fill_price_paise = x.avg_price_paise;
                    r.avg_price_paise = x.avg_price_paise;
                    r.remainder_qty = Some(x.qty.saturating_sub(filled));
                    r.worse_than_model = Some(false);
                },
                &mut seq,
            );
        }
        if filled < x.qty {
            let remainder = x.qty.saturating_sub(filled);
            match closed {
                Ok(reason) => emit(
                    LiveOrderEventKind::Cancel,
                    &|r| {
                        r.order_id = Some(order_id.to_owned());
                        r.remainder_qty = Some(remainder);
                        r.reason = Some(reason.clone());
                    },
                    &mut seq,
                ),
                Err(reason) => emit(
                    LiveOrderEventKind::Reject,
                    &|r| {
                        r.remainder_qty = Some(x.qty.max(0));
                        r.reason = Some(reason.clone());
                    },
                    &mut seq,
                ),
            }
        }
        out
    }

    #[test]
    fn test_execution_rows_equal_previous_emit_rows() {
        let cases: [(i64, i64, Result<String, String>); 5] = [
            (20, 20, Ok(remainder_reason(20).to_owned())), // full fill
            (20, 10, Ok(remainder_reason(10).to_owned())), // partial + cancel
            (20, 0, Ok(remainder_reason(0).to_owned())),   // no fill
            (
                20,
                10,
                Ok("remainder_after_window;oms_cancel_refused:rate".to_owned()),
            ), // local close
            (
                20,
                0,
                Err("cancel_refused:x;local_close_failed:y".to_owned()),
            ), // reject
        ];
        for (qty, filled, closed) in cases {
            let x = execution(qty, filled, false);
            let outcome = PaperOutcome {
                order_id: "PAPER-7".to_owned(),
                api_rtt_us: Some(42),
                filled,
                closed: closed.clone(),
            };
            let mut seq = x.next_seq;
            let mut got = Vec::new();
            execution_rows(&x, 1_234, &outcome, &mut seq, &mut got);
            let want = previous_emit_rows(&x, 1_234, "PAPER-7", Some(42), filled, &closed);
            assert_eq!(got, want, "qty {qty} filled {filled}");
            assert_eq!(seq, x.next_seq + i32::try_from(want.len()).expect("fits"));
        }
    }

    #[test]
    fn test_reject_row_and_order_row_stamp_seq_and_ts() {
        let x = execution(30, 0, false);
        let mut seq = 2;
        let r = reject_row(&x, 9, "risk:halt".to_owned(), &mut seq);
        assert_eq!(seq, 3);
        assert_eq!(r.ts_ist_nanos, 9);
        assert_eq!(r.event, LiveOrderEventKind::Reject);
        assert_eq!(r.remainder_qty, Some(30));
        assert_eq!(r.reason.as_deref(), Some("risk:halt"));
        let mut s = 5;
        let o = order_row(&x.base, 11, LiveOrderEventKind::Ack, &mut s);
        assert_eq!((o.seq, s, o.ts_ist_nanos), (5, 6, 11));
        let mut a = o.clone();
        fill_ack(&mut a, "PAPER-1");
        fill_sent(&mut a, "PAPER-1", None);
        fill_cancel(&mut a, "PAPER-1", 3, "x".to_owned());
        fill_fill(&mut a, "PAPER-1", &x, 0);
        assert_eq!(a.order_id.as_deref(), Some("PAPER-1"));
    }

    #[test]
    fn test_fill_sent_fill_ack_fill_fill_fill_cancel_fill_reject_set_their_fields() {
        let x = execution(40, 30, false);
        let mut r = x.base.clone();
        fill_sent(&mut r, "PAPER-2", Some(9));
        assert_eq!(
            (r.order_id.as_deref(), r.api_rtt_us),
            (Some("PAPER-2"), Some(9))
        );
        let mut r = x.base.clone();
        fill_ack(&mut r, "PAPER-2");
        assert_eq!(r.order_id.as_deref(), Some("PAPER-2"));
        let mut r = x.base.clone();
        fill_fill(&mut r, "PAPER-2", &x, 30);
        assert_eq!(
            (r.fill_qty, r.remainder_qty, r.avg_price_paise),
            (Some(30), Some(10), Some(10_000))
        );
        assert_eq!(r.worse_than_model, Some(false));
        let mut r = x.base.clone();
        fill_cancel(&mut r, "PAPER-2", 10, "remainder_after_window".to_owned());
        assert_eq!(
            (r.remainder_qty, r.reason.as_deref()),
            (Some(10), Some("remainder_after_window"))
        );
        let mut r = x.base.clone();
        fill_reject(&mut r, &x, "risk:halt".to_owned());
        assert_eq!(
            (r.remainder_qty, r.reason.as_deref()),
            (Some(40), Some("risk:halt"))
        );
    }

    #[test]
    fn test_hand_off_wait_us_is_sent_minus_handed_off() {
        assert_eq!(hand_off_wait_us(1_000_000, 3_500_000), 2_500);
        assert_eq!(hand_off_wait_us(3_500_000, 1_000_000), -2_500);
        assert_eq!(hand_off_wait_us(i64::MIN, i64::MAX), i64::MAX / 1_000);
    }

    #[test]
    fn test_remainder_reason_names_none_or_part() {
        assert_eq!(remainder_reason(0), "no_fill_in_window");
        assert_eq!(remainder_reason(1), "remainder_after_window");
    }

    #[test]
    fn test_position_report_takes_back_the_shares_the_chain_counted() {
        let mut x = execution(50, 40, false);
        x.lot_size = 10;
        x.side = Side::Buy;
        let r = position_report(&x, 3);
        assert_eq!(r.expected_shares, 40);
        assert_eq!(r.runtime_net_shares, 30);
        assert_eq!(r.segment, ExchangeSegment::NseEquity.binary_code());
        x.side = Side::Sell;
        assert_eq!(position_report(&x, -1).expected_shares, -40);
        assert_eq!(position_report(&x, -1).runtime_net_shares, -10);
    }

    #[test]
    fn test_clamp_exit_cuts_to_the_held_position() {
        let x = execution(50, 50, true);
        assert!(clamp_exit(0, &x).is_none(), "nothing held");
        assert!(clamp_exit(-2, &x).is_none(), "a sell exit needs a long");
        let c = clamp_exit(2, &x).expect("long held");
        assert_eq!((c.qty, c.filled_qty, c.base.qty), (20, 20, 20));
    }
}
