//! Charges beside the risk book (feature item 31): the engine owns the
//! charge ledger so the daily reset, the crash-safe checkpoint and the loss
//! check move together. Without a ledger every path here is a no-op and the
//! engine behaves exactly as before.

use tickvault_common::error_code::ErrorCode;
use tickvault_common::types::ExchangeSegment;
use tracing::warn;

use super::RiskEngine;
use crate::charges::ledger::{ChargeLedger, ChargeSnapshot, ChargedFill, FillOutcome};

const PAISE_PER_RUPEE: f64 = 100.0;

impl RiskEngine {
    /// Gives the engine its charge books. Called once, before a checkpoint is
    /// restored.
    pub fn set_charge_ledger(&mut self, ledger: ChargeLedger) {
        self.charges = Some(ledger);
    }

    /// Today's charge books, when charges are on. O(1).
    #[must_use]
    pub const fn charge_ledger(&self) -> Option<&ChargeLedger> {
        self.charges.as_ref()
    }

    /// Books the charge of a fill just recorded. `None` when charges are off.
    /// O(1), once per fill.
    pub fn book_fill_charge(&mut self, fill: &ChargedFill) -> Option<FillOutcome> {
        let ledger = self.charges.as_mut()?;
        let outcome = ledger.add(fill);
        self.state_revision = self.state_revision.wrapping_add(1);
        self.publish_charges();
        Some(outcome)
    }

    /// Empties the charge books with the rest of the day.
    pub(super) fn reset_charges(&mut self) {
        if let Some(ledger) = self.charges.as_mut() {
            ledger.reset_daily();
        }
        self.publish_charges();
    }

    /// The charge gauges, local `/metrics` only. Called whenever the books
    /// change (fill, reset, restore), never per tick or mark. O(1).
    fn publish_charges(&self) {
        let Some(ledger) = self.charges.as_ref() else {
            return;
        };
        metrics::gauge!("tv_charges_today").set(rupees(ledger.booked_paise()));
        metrics::gauge!("tv_charges_exit_estimate").set(rupees(ledger.exit_estimate_total_paise()));
        metrics::gauge!("tv_charges_unknown_fills").set(f64::from(ledger.refused()));
    }

    /// Today's profit after charges if every open position were closed now,
    /// rupees. `None` when charges are off, or when one of today's charges
    /// could not be worked out: the number would look better than the truth.
    /// O(1).
    #[must_use]
    pub fn net_pnl_if_closed(&self) -> Option<f64> {
        let ledger = self.charges.as_ref()?;
        (ledger.refused() == 0)
            .then(|| self.total_realized_pnl + self.unrealized_total - ledger.deduction_rupees())
    }

    /// The profit the loss stop judges: after charges only when the ledger's
    /// `net_loss_stop` is on, else `gross` unchanged. Known charges are taken
    /// off even when others are unknown (never better than gross). O(1).
    pub(super) fn loss_basis(&self, gross: f64) -> f64 {
        // Local `/metrics` only. NaN while a charge is unknown: the last known
        // number would look like today's.
        if self.charges.is_some() {
            metrics::gauge!("tv_net_pnl").set(self.net_pnl_if_closed().unwrap_or(f64::NAN));
        }
        match self.charges.as_ref() {
            Some(l) if l.net_loss_stop() => gross - l.deduction_rupees(),
            _ => gross,
        }
    }

    /// Whether today's loss is at or over the limit, or cannot be told: the
    /// very number the loss stop judges (after charges when `net_loss_stop` is
    /// on), so the owner's resume never lets go what the stop would halt again
    /// a second later. O(1).
    #[must_use]
    pub fn daily_loss_limit_broken(&self) -> bool {
        let (pnl, limit) = self.daily_loss_state();
        !pnl.is_finite() || !limit.is_finite() || (pnl < 0.0 && pnl.abs() >= limit)
    }

    /// With the net loss stop on and a charge unknown, an order that does not
    /// bring the position toward flat is refused; one that does always
    /// passes. O(1).
    pub(super) fn entry_blocked_by_unknown_charge(&self, held: i32, after: i64) -> bool {
        let held = i64::from(held);
        let reduces = after != held
            && after.unsigned_abs() < held.unsigned_abs()
            && (after == 0 || (after > 0) == (held > 0));
        !reduces
            && self
                .charges
                .as_ref()
                .is_some_and(|l| l.net_loss_stop() && l.refused() > 0)
    }

    pub(super) fn snapshot_charges(&self) -> ChargeSnapshot {
        self.charges
            .as_ref()
            .map(ChargeLedger::snapshot)
            .unwrap_or_default()
    }

    /// Takes the charges back beside the restored positions. A part that is
    /// missing reads as unknown, never as zero, and never halts anything.
    pub(super) fn restore_charges(&mut self, snap: &ChargeSnapshot) {
        let traded = self
            .positions
            .keys()
            .copied()
            .filter(|(_, segment)| *segment != ExchangeSegment::IdxI);
        if let Some(ledger) = self.charges.as_mut()
            && !ledger.restore(snap, traded)
        {
            warn!(
                code = ErrorCode::RiskGapPositionPnl.code_str(),
                source = "charges_not_restored",
                "RISK-GAP-02: today's paper positions came back without all their charges; \
                 profit after charges is unknown until the daily reset"
            );
        }
        self.publish_charges();
    }
}

/// Paise as rupees, for a gauge.
// APPROVED: a display figure; exact below 2^53 paise.
#[allow(clippy::cast_precision_loss)]
fn rupees(paise: i64) -> f64 {
    paise as f64 / PAISE_PER_RUPEE
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::charges::ledger::test_support::{fill, ledger};
    use crate::risk::types::{RiskBreach, RiskCheck};
    use proptest::prelude::*;

    const NSE: ExchangeSegment = ExchangeSegment::NseFno;

    /// Capital Rs 10,000 at 2%: the stop is Rs 200.
    fn engine(net_loss_stop: Option<bool>) -> RiskEngine {
        let mut r = RiskEngine::new(2.0, 1_000, 10_000.0);
        if let Some(net) = net_loss_stop {
            r.set_charge_ledger(ledger(net));
        }
        r
    }

    fn flat_trade(r: &mut RiskEngine) {
        for buy in [true, false] {
            r.record_fill_in_segment(7, NSE, if buy { 1 } else { -1 }, 100.0, 65);
            r.book_fill_charge(&fill(7, buy, 65, 10_000));
        }
    }

    /// Four flat round trips cost about Rs 250 in fees. Only the net stop
    /// sees it; the old stop behaves exactly as with no ledger at all.
    #[test]
    fn test_loss_basis_stops_on_fees_only_when_the_switch_is_on() {
        for (switch, halts) in [(None, false), (Some(false), false), (Some(true), true)] {
            let mut r = engine(switch);
            for _ in 0..4 {
                flat_trade(&mut r);
            }
            assert_eq!(r.evaluate_daily_loss_halt(), halts, "{switch:?}");
            assert_eq!(r.check_order_in_segment(7, NSE, 1).is_approved(), !halts);
        }
    }

    /// The owner's resume asks this: it must answer as the loss stop does,
    /// fees included, before the stop itself has fired.
    #[test]
    fn test_daily_loss_limit_broken_judges_the_number_the_stop_judges() {
        for (switch, broken) in [(None, false), (Some(false), false), (Some(true), true)] {
            let mut r = engine(switch);
            assert!(!r.daily_loss_limit_broken(), "{switch:?}: a fresh day");
            for _ in 0..4 {
                flat_trade(&mut r);
            }
            assert!(!r.is_halted(), "{switch:?}: the stop has not looked yet");
            assert_eq!(r.daily_loss_limit_broken(), broken, "{switch:?}");
        }
        // A gross loss counts with or without a ledger.
        let mut r = engine(None);
        r.record_fill_in_segment(7, NSE, 1, 100.0, 65);
        r.record_fill_in_segment(7, NSE, -1, 90.0, 65);
        assert!(r.daily_loss_limit_broken(), "650 lost against 200");
    }

    /// Exactly at the limit is broken, one paisa less is not, and a number
    /// nobody can read is. Each answer is the one the stop itself gives.
    #[test]
    fn test_daily_loss_limit_broken_at_the_limit_one_paisa_either_side_zero_and_negative() {
        for switch in [None, Some(false), Some(true)] {
            for (pnl, broken) in [
                (0.0, false),
                (-0.0, false),
                (-0.01, false),
                (-199.99, false),
                (-200.0, true),
                (-200.01, true),
                (199.99, false),
                (200.0, false),
                (1.0e9, false),
                (f64::NAN, true),
                (f64::INFINITY, true),
                (f64::NEG_INFINITY, true),
            ] {
                let mut r = engine(switch);
                r.total_realized_pnl = pnl;
                assert_eq!(r.daily_loss_limit_broken(), broken, "{switch:?} {pnl}");
                assert_eq!(r.evaluate_daily_loss_halt(), broken, "{switch:?} {pnl}");
            }
        }
        // A limit of zero: no loss is fine, the first paisa is not.
        let mut r = RiskEngine::new(0.0, 1_000, 10_000.0);
        assert!(!r.daily_loss_limit_broken());
        r.total_realized_pnl = -0.01;
        assert!(r.daily_loss_limit_broken());
        // A limit nobody can read.
        for capital in [f64::NAN, f64::INFINITY] {
            let mut r = engine(None);
            r.capital = capital;
            assert!(r.daily_loss_limit_broken(), "{capital}");
        }
    }

    /// One paisa of fees decides it, and only with the switch on.
    #[test]
    fn test_daily_loss_limit_broken_counts_fees_at_the_limit_boundary() {
        for (switch, broken) in [(Some(false), false), (Some(true), true)] {
            let mut r = engine(switch);
            r.book_fill_charge(&fill(7, true, 65, 10_000));
            let owed = r
                .charge_ledger()
                .map_or(0.0, ChargeLedger::deduction_rupees);
            assert!(owed > 1.0, "{owed}");
            r.total_realized_pnl = -200.0 + owed + 0.01;
            assert!(!r.daily_loss_limit_broken(), "{switch:?}: a paisa under");
            r.total_realized_pnl = -200.0 + owed - 0.01;
            assert_eq!(r.daily_loss_limit_broken(), broken, "{switch:?}");
        }
    }

    #[test]
    fn test_net_pnl_if_closed_takes_booked_and_exit_charges_off() {
        let mut r = engine(Some(false));
        r.record_fill_in_segment(7, NSE, 1, 100.0, 65);
        assert!(matches!(
            r.book_fill_charge(&fill(7, true, 65, 10_000)),
            Some(FillOutcome::Charged(_))
        ));
        r.update_market_price_in_segment(7, NSE, 110.0);
        let net = r.net_pnl_if_closed().expect("known");
        assert!((net - (650.0 - 62.66)).abs() < 1e-6, "{net}");
        // One unknown charge: no number rather than a flattering one.
        let mut unknown = fill(8, true, 65, 10_000);
        unknown.known_option = false;
        r.book_fill_charge(&unknown);
        assert_eq!(r.net_pnl_if_closed(), None);
    }

    #[test]
    fn test_set_charge_ledger_is_what_turns_book_fill_charge_and_charge_ledger_on() {
        let f = fill(7, true, 65, 10_000);
        let mut r = engine(None);
        assert!(r.book_fill_charge(&f).is_none() && r.charge_ledger().is_none());
        assert_eq!(r.net_pnl_if_closed(), None);
        r.set_charge_ledger(ledger(false));
        assert!(r.book_fill_charge(&f).is_some());
        assert!(r.charge_ledger().is_some_and(|l| l.booked_paise() > 0));
    }

    /// The last value set on each gauge.
    #[derive(Default)]
    struct Gauges(std::sync::Mutex<Vec<(String, std::sync::Arc<Cell>)>>);

    #[derive(Default)]
    struct Cell(std::sync::Mutex<Option<f64>>);

    impl metrics::GaugeFn for Cell {
        fn increment(&self, _: f64) {}
        fn decrement(&self, _: f64) {}
        fn set(&self, value: f64) {
            *self.0.lock().expect("lock") = Some(value);
        }
    }

    impl metrics::Recorder for Gauges {
        fn describe_counter(
            &self,
            _: metrics::KeyName,
            _: Option<metrics::Unit>,
            _: metrics::SharedString,
        ) {
        }
        fn describe_gauge(
            &self,
            _: metrics::KeyName,
            _: Option<metrics::Unit>,
            _: metrics::SharedString,
        ) {
        }
        fn describe_histogram(
            &self,
            _: metrics::KeyName,
            _: Option<metrics::Unit>,
            _: metrics::SharedString,
        ) {
        }
        fn register_counter(
            &self,
            _: &metrics::Key,
            _: &metrics::Metadata<'_>,
        ) -> metrics::Counter {
            metrics::Counter::noop()
        }
        fn register_gauge(&self, key: &metrics::Key, _: &metrics::Metadata<'_>) -> metrics::Gauge {
            let cell = std::sync::Arc::new(Cell::default());
            self.0
                .lock()
                .expect("lock")
                .push((key.name().to_owned(), std::sync::Arc::clone(&cell)));
            metrics::Gauge::from_arc(cell)
        }
        fn register_histogram(
            &self,
            _: &metrics::Key,
            _: &metrics::Metadata<'_>,
        ) -> metrics::Histogram {
            metrics::Histogram::noop()
        }
    }

    impl Gauges {
        fn last(&self, name: &str) -> Option<f64> {
            let all = self.0.lock().expect("lock");
            all.iter()
                .rev()
                .filter(|(n, _)| n == name)
                .find_map(|(_, c)| *c.0.lock().expect("lock"))
        }
    }

    /// The daily reset leaves the gauges of an empty day: yesterday's fees are
    /// not today's loss.
    #[test]
    fn test_regression_reset_daily_publishes_no_profit_and_no_fees_of_yesterday() {
        let gauges = Gauges::default();
        metrics::with_local_recorder(&gauges, || {
            let mut r = engine(Some(true));
            flat_trade(&mut r);
            r.evaluate_daily_loss_halt();
            assert!(gauges.last("tv_net_pnl").is_some_and(|v| v < 0.0));
            assert!(gauges.last("tv_daily_pnl").is_some_and(|v| v < 0.0));
            r.reset_daily();
        });
        for name in ["tv_net_pnl", "tv_daily_pnl", "tv_charges_today"] {
            assert_eq!(gauges.last(name), Some(0.0), "{name}");
        }
    }

    #[test]
    fn test_entry_blocked_by_unknown_charge_never_blocks_an_exit() {
        let mut r = engine(Some(true));
        r.record_fill_in_segment(7, NSE, 3, 100.0, 65);
        r.book_fill_charge(&fill(7, true, 195, 10_000));
        let mut unknown = fill(8, true, 65, 10_000);
        unknown.known_option = false;
        r.book_fill_charge(&unknown);
        for exit in [-1, -2, -3] {
            assert!(r.check_order_in_segment(7, NSE, exit).is_approved());
        }
        // More of the same, a fresh contract, and a flip through zero.
        for (sid, lots) in [(7, 1), (9, 1), (9, -1), (7, -4), (7, -6)] {
            assert!(matches!(
                r.check_order_in_segment(sid, NSE, lots),
                RiskCheck::Rejected {
                    breach: RiskBreach::ChargesUnknown,
                    ..
                }
            ));
        }
        assert!(!r.is_halted(), "a refusal, not a halt");
        r.reset_daily();
        assert!(r.check_order_in_segment(9, NSE, 1).is_approved());
        assert!(!r.entry_blocked_by_unknown_charge(0, 1));
    }

    #[test]
    fn test_charges_survive_a_restart_and_a_file_without_them_reads_unknown() {
        let mut r = engine(Some(true));
        r.record_fill_in_segment(7, NSE, 1, 100.0, 65);
        r.book_fill_charge(&fill(7, true, 65, 10_000));
        let mut snap = r.snapshot_safety_state();
        let mut back = engine(Some(true));
        back.restore_safety_state(&snap).expect("restores");
        assert_eq!(
            back.charge_ledger().map(ChargeLedger::booked_paise),
            r.charge_ledger().map(ChargeLedger::booked_paise)
        );
        assert!(back.check_order_in_segment(9, NSE, 1).is_approved());
        snap.charges = ChargeSnapshot::default();
        back.restore_safety_state(&snap).expect("still restores");
        assert!(!back.is_halted());
        assert!(!back.check_order_in_segment(9, NSE, 1).is_approved());
        assert!(back.check_order_in_segment(7, NSE, -1).is_approved());
    }

    proptest! {
        /// Any stream of fills, marks and order checks. With the switch off
        /// the engine answers exactly as one that has no ledger at all; with
        /// it on, the stop judges gross less every booked and exit charge.
        #[test]
        fn proptest_net_loss_stop_off_is_the_old_engine_and_on_is_net(
            steps in proptest::collection::vec(
                (0u64..3, any::<bool>(), 1i32..5, 100i64..50_000, 0u8..3), 1..60)
        ) {
            let mut plain = engine(None);
            let mut off = engine(Some(false));
            let mut on = engine(Some(true));
            for (sid, buy, lots, paise, kind) in steps {
                let signed = if buy { lots } else { -lots };
                let price = paise as f64 / 100.0;
                let mut charged = fill(sid, buy, i64::from(lots) * 65, paise);
                charged.new_order = kind != 2;
                for r in [&mut plain, &mut off, &mut on] {
                    if kind == 1 {
                        r.update_market_price_in_segment(sid, NSE, price);
                    } else {
                        r.record_fill_in_segment(sid, NSE, signed, price, 65);
                        r.book_fill_charge(&charged);
                    }
                }
                prop_assert_eq!(
                    plain.check_order_in_segment(sid, NSE, signed),
                    off.check_order_in_segment(sid, NSE, signed)
                );
                prop_assert_eq!(plain.evaluate_daily_loss_halt(), off.evaluate_daily_loss_halt());
                prop_assert_eq!(plain.daily_loss_state(), off.daily_loss_state());
                let gross = on.total_realized_pnl() + on.total_unrealized_pnl();
                let owed = on.charge_ledger().map_or(0.0, ChargeLedger::deduction_rupees);
                prop_assert!((on.daily_loss_state().0 - (gross - owed)).abs() < 1e-6);
                prop_assert_eq!(on.net_pnl_if_closed(), Some(on.daily_loss_state().0));
                prop_assert!(on.daily_loss_state().0 <= gross);
            }
        }
    }
}
