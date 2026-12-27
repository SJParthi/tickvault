//! The exit watch's side of the paper chain (`[live_fill.exit_watch]`, OFF by
//! default): hands [`ExitWatch`] what the chain sees and sends the exits it
//! asks for through the chain's own `decide`, so a watched exit is priced,
//! clamped and written down exactly like a strategy exit.
//!
//! With the watch off every hook returns at once and the chain behaves as it
//! did before this module.
//!
//! An exit owed is sent on the newest FINAL stream second, priced from the
//! newest trade: its first fill second is the next one. When a fill window
//! ends short, the next order's window starts one second after it (that one
//! second fills nothing), so a contract that trades rarely is still followed.
//!
//! brutex re-prices an exit every 1 or 2 second block without a gap; this
//! chain re-prices it every `window_secs` (15 s) because each order also
//! costs a place and a cancel of the order budget. brutex also carries small
//! volume shares over until they make a lot; here a window that filled no
//! whole lot for want of volume is followed by a full `max_fill_seconds` one.
//!
//! Cost: see [`super::super::exit_watch`]; each order sent costs what a
//! strategy order costs.

use tickvault_common::config::LiveFillExitWatchConfig;

use super::super::exit_rules::rules_from_settings;
use super::super::exit_watch::{
    ExitCounters, ExitTag, ExitWatch, ExitWhy, PositionNow, REASON_NOT_CLOSED, Step,
};
use super::*;

/// Refusals of a strategy exit that say nothing against its candle: the exit
/// is owed and sent again.
const RETRY_REASONS: [&str; 4] = [
    REASON_NO_CONTRACT_SPEC,
    REASON_BAD_LAST_PRICE,
    REASON_LIMIT_REFUSED,
    REASON_HELD_ORDERS_FULL,
];

/// The chain's exit-watch state. Empty unless enabled.
#[derive(Debug, Default)]
pub(super) struct ExitLink {
    watch: Option<Box<ExitWatch>>,
    /// With the day's own clock times ([`Self::set_times`]).
    config: Option<LiveFillExitWatchConfig>,
    /// As it was handed in.
    base: Option<LiveFillExitWatchConfig>,
    /// Set while a watched exit goes through `decide`.
    pub(super) tag: Option<ExitTag>,
    /// The last refusal `decide` wrote, `None` when it held the order.
    pub(super) refusal: Option<&'static str>,
}

impl ExitLink {
    /// Shares that remain after an exit of `ki` the watch already asks for;
    /// `None` when it asks for none. O(1).
    pub(super) fn owed_keep(&self, ki: u32) -> Option<i64> {
        self.watch.as_ref()?.owed_keep(ki)
    }

    /// The strategy slot whose entry is checked and held next: an intent id is
    /// unique per strategy, not per contract.
    pub(super) fn set_asker(&mut self, slot: u8) {
        if let Some(w) = self.watch.as_mut() {
            w.set_asker(slot);
        }
    }
}

impl ExitLink {
    pub(super) fn config(&self) -> Option<LiveFillExitWatchConfig> {
        self.config
    }

    /// The config as it was handed in, for another day's chain.
    pub(super) fn base(&self) -> Option<LiveFillExitWatchConfig> {
        self.base
    }

    /// Works `times` out from the config that was handed in and uses them:
    /// a special day squares off before its own end, not at 15:10. Cold.
    pub(super) fn set_times(
        &mut self,
        times: impl FnOnce(LiveFillExitWatchConfig) -> LiveFillExitWatchConfig,
    ) {
        self.config = self.base.map(times);
        if let (Some(w), Some(c)) = (self.watch.as_mut(), self.config) {
            w.set_times(c);
        }
    }

    pub(super) fn clear(&mut self) {
        if let Some(w) = self.watch.as_mut() {
            w.clear();
        }
    }

    /// The reason text of an order's first row: the watched exit's, or (watch
    /// on) the stop, target and intent id the strategy gave. `None` with the
    /// watch off. Allocates, per order.
    pub(super) fn row_note(&self, intent: &OrderIntent) -> Option<String> {
        if let Some(t) = self.tag {
            return Some(t.text());
        }
        self.config?;
        Some(match intent.kind {
            IntentKind::Entry => format!(
                "stop={};target={};intent={}",
                intent.stop_loss, intent.target, intent.intent_id
            ),
            IntentKind::Exit => format!("strategy;intent={}", intent.intent_id),
        })
    }

    /// The extra row of a watched exit, from its Built row.
    pub(super) fn marker_row(&self, built: &LiveOrderEvent) -> Option<Box<LiveOrderEvent>> {
        let t = self.tag?;
        let mut m = built.clone();
        m.event = t.event;
        Some(Box::new(m))
    }

    /// See [`ExitWatch::judge_entry`]. No refusal and no levels with the
    /// watch off.
    pub(super) fn judge_entry(
        &self,
        ki: u32,
        intent: &OrderIntent,
        last_paise: i64,
        bar: &ClosedBar,
    ) -> Result<EntryLevels, &'static str> {
        self.watch.as_ref().map_or(Ok(EntryLevels::default()), |w| {
            let sod = bar.bucket_end_secs.rem_euclid(SECS_PER_DAY);
            w.judge_entry(ki, intent, last_paise, sod)
        })
    }

    /// A paper order of `ki` goes to the runtime.
    pub(super) fn order_sent(&mut self, ki: u32) {
        if let Some(w) = self.watch.as_mut() {
            w.order_sent(ki);
        }
    }

    /// The runtime answered a paper order of `ki`, or never got it.
    pub(super) fn order_answered(&mut self, ki: u32) {
        if let Some(w) = self.watch.as_mut() {
            w.order_answered(ki);
        }
    }

    pub(super) fn entry_held(&mut self, ki: u32, intent_id: u64, bar: &ClosedBar) {
        if let Some(w) = self.watch.as_mut() {
            w.entry_held(
                ki,
                intent_id,
                bar.close,
                bar.last_tick_exchange_secs,
                bar.last_tick_receipt_ns,
            );
        }
    }
}

impl<E: StrategyEngine> LiveFillChain<E> {
    /// Turns the exit watch on, with the recipe's own `settings.live_exits`
    /// rules. Cold, before the first tick.
    ///
    /// # Errors
    /// The recipe's rules could not be used.
    pub fn enable_exit_watch(&mut self, config: LiveFillExitWatchConfig) -> Result<(), ChainError> {
        let rules =
            rules_from_settings(&self.setup.recipe.settings).map_err(ChainError::ExitRules)?;
        self.exits.watch = Some(Box::new(ExitWatch::new(
            config,
            rules,
            self.setup.universe.len(),
            self.params.max_fill_seconds,
        )));
        self.exits.base = Some(config);
        let day = self.day;
        self.exits
            .set_times(|c| super::super::special_day_gate::exit_times_for(c, day));
        Ok(())
    }

    /// The exit watch's totals, `None` with the watch off. O(1).
    #[must_use]
    pub fn exit_counters(&self) -> Option<ExitCounters> {
        self.exits.watch.as_ref().map(|w| w.counters())
    }

    /// One order's fill window: the owner's `max_fill_seconds`, or, while the
    /// watch is on, the watched exit's own or the shorter exit window. O(1).
    pub(super) fn fill_window_secs(&self, exit: bool) -> u32 {
        let full = self.params.max_fill_seconds.max(1);
        match (self.exits.tag, self.exits.config) {
            (Some(t), _) if exit => t.window_secs.clamp(1, full),
            (None, Some(c)) if exit => c.window_secs.clamp(1, full),
            _ => full,
        }
    }

    /// Shares an exit on `side` could close: the position sent so far plus
    /// what entries still held will open (as `decide` sizes it). O(64).
    fn closable(&self, ki: u32, side: Side) -> i64 {
        let of = |s| i64::try_from(self.pending.held_entry_qty(ki, s)).unwrap_or(i64::MAX);
        let held = self
            .net_shares
            .get(ki as usize)
            .copied()
            .unwrap_or(0)
            .saturating_add(of(Side::Buy).saturating_sub(of(Side::Sell)));
        match side {
            Side::Sell => held.max(0),
            Side::Buy => held.saturating_neg().max(0),
        }
    }

    /// Shares that should remain once strategy exit `intent` is done, given
    /// `can` shares closable when it was asked. `None` when it closes nothing.
    fn keep_after(&self, ki: u32, intent: &OrderIntent, can: i64) -> Option<i64> {
        if can <= 0 || intent.qty_lots == 0 {
            return None;
        }
        let owed = self.exits.watch.as_ref()?.owed_keep(ki);
        let wanted = self.setup.contracts.get(&intent.key).map_or(can, |c| {
            i64::from(intent.qty_lots).saturating_mul(i64::from(c.lot_size.max(1)))
        });
        Some(owed.unwrap_or(can).saturating_sub(wanted).max(0))
    }

    /// `decide` for an order the strategy asked for. With the watch on, an
    /// exit that was held, or refused for a reason that is not about its
    /// candle, is owed until it is done.
    pub(super) fn decide_strategy_intent(&mut self, intent: &OrderIntent, bar: &ClosedBar) {
        let exit_of = match self.exits.config {
            Some(_) if intent.kind == IntentKind::Exit && intent.key == bar.key => {
                self.key_index(&bar.key)
            }
            _ => None,
        };
        let Some(ki) = exit_of else {
            self.decide(intent, bar);
            return;
        };
        let can = self.closable(ki, intent.side);
        let keep = self.keep_after(ki, intent, can);
        self.exits.refusal = None;
        self.decide(intent, bar);
        let refusal = self.exits.refusal.take();
        let (Some(keep), Some(w)) = (keep, self.exits.watch.as_mut()) else {
            return;
        };
        match refusal {
            None => {
                if w.owe(ki, ExitWhy::Strategy, keep, bar.bucket_end_secs) {
                    w.strategy_exit_held(ki);
                }
            }
            Some(r) if RETRY_REASONS.contains(&r) => {
                w.owe(ki, ExitWhy::Strategy, keep, bar.bucket_end_secs);
            }
            // Its candle was not to be trusted (owner rule 2026-11-12).
            Some(_) => w.note_untrusted_signal(),
        }
    }

    /// An order the strategy raised on a TICK of second `sec`: an exit of a
    /// watched position is owed and goes out on the next final second, so it
    /// is never priced on a second before it was asked. `false` (the caller
    /// refuses it with a row, as before) for an entry, with the watch off, or
    /// when there is nothing to close. O(64), per intent.
    pub(super) fn owe_tick_exit(&mut self, intent: &OrderIntent, sec: i64) -> bool {
        if intent.kind != IntentKind::Exit
            || self.exits.config.is_none()
            // Another strategy's trade: refused with a row, never closed.
            || self.closes_anothers(intent)
        {
            return false;
        }
        let Some(ki) = self.key_index(&intent.key) else {
            return false;
        };
        let can = self.closable(ki, intent.side);
        let Some(keep) = self.keep_after(ki, intent, can) else {
            return false;
        };
        self.exits
            .watch
            .as_mut()
            .is_some_and(|w| w.owe(ki, ExitWhy::Strategy, keep, sec))
    }

    /// A final traded second. One array read when `ki` is not watched.
    pub(super) fn watch_second(&mut self, ki: u32, sb: &SecondBar, bar: &ClosedBar) {
        if let Some(w) = self.exits.watch.as_mut() {
            w.on_second(
                ki,
                (sb.sec, sb.high_paise, sb.low_paise),
                bar.close,
                bar.last_tick_receipt_ns,
            );
        }
    }

    /// An order left the held book. O(1), plus one O(256) taint lookup for a
    /// tainted strategy exit.
    pub(super) fn watch_order_done(&mut self, done: &Finished<OrderMeta>) {
        let Some(w) = self.exits.watch.as_mut() else {
            return;
        };
        let (order, bad_candle) = match done {
            Finished::LatePrice { order } => (order, true),
            Finished::Tainted { order, .. } => (
                order,
                self.taints
                    .taint_of(order.candle_open_secs, order.candle_end_secs)
                    .is_some(),
            ),
            Finished::LateFillPrice { order }
            | Finished::Filled { order, .. }
            | Finished::Refused { order, .. } => (order, false),
        };
        if !order.meta.exit {
            w.entry_done(order.key_index);
            return;
        }
        match done {
            // Volume was the limit, not the price.
            Finished::Filled {
                summary,
                beyond_limit_qty,
                beyond_limit_seconds,
                ..
            } => w.exit_window_ended(
                order.key_index,
                *beyond_limit_qty == 0
                    && !*beyond_limit_seconds
                    && summary.filled_qty < u64::from(order.meta.lot_size.max(1)),
            ),
            // No traded second at all, or nothing the model could price.
            Finished::Refused { .. } => w.exit_window_ended(order.key_index, true),
            _ => {}
        }
        if bad_candle && !order.meta.watched {
            w.forget_strategy_exit(order.key_index);
        }
    }

    /// An entry's fill of `signed` shares was sent to the runtime.
    pub(super) fn watch_entry_filled(
        &mut self,
        ki: u32,
        signed: i64,
        price_paise: i64,
        first_sec: i64,
        levels: EntryLevels,
    ) {
        let net = self.net_shares.get(ki as usize).copied().unwrap_or(0);
        if let Some(w) = self.exits.watch.as_mut() {
            w.entry_filled(ki, (signed, net), price_paise, first_sec, levels);
        }
    }

    /// Once per final stream second: every watched position is asked what it
    /// is owed. O(1) with the watch off or no new second, else O(watched).
    pub(super) fn run_exit_watch(&mut self, stream_ns: i64) {
        if self.exits.watch.is_none() || self.awaiting_day_setup() {
            return;
        }
        let sec = stream_ns
            .saturating_sub(self.wait_ns())
            .div_euclid(NANOS_PER_SEC)
            .saturating_sub(1);
        // The opening wait can hold a second back longer: its round runs then.
        if !self.clock.second_final(sec, stream_ns) {
            return;
        }
        let Some(mut w) = self.exits.watch.take() else {
            return;
        };
        if w.begin_round(sec) {
            w.note_overflow(self.sink.overflowed());
            for i in 0..w.slots() {
                self.exit_step(&mut w, i, sec);
            }
        }
        self.exits.watch = Some(w);
    }

    fn exit_step(&mut self, w: &mut ExitWatch, i: usize, sec: i64) {
        let Some(ki) = w.slot_key(i) else {
            return;
        };
        let k = ki as usize;
        let now = PositionNow {
            net: self.net_shares.get(k).copied().unwrap_or(0),
            any_held: self.pending.has_held(ki),
            exit_held: self.pending.has_held_exit(ki),
        };
        let (side, shares, worst_paise) = match w.plan(i, sec, now) {
            Step::Nothing => return,
            Step::Send { side, shares } => (side, shares, None),
            Step::NotClosed {
                side,
                shares,
                worst_paise,
            } => (side, shares, Some(worst_paise)),
        };
        let (Some(key), Some((price, trade_sec, receipt_ns))) =
            (self.setup.universe.get(k).copied(), w.last_trade(i))
        else {
            return;
        };
        let end = sec.saturating_add(1);
        self.exits.tag = w.tag(i, shares, sec);
        if worst_paise.is_none() && !self.trusts_second(ki, sec) {
            self.exits.tag = None;
            w.waited();
            return;
        }
        let lot = self
            .setup
            .contracts
            .get(&key)
            .map_or(1, |c| i64::from(c.lot_size.max(1)));
        // Whole lots, never fewer than the shares left; `decide` and the
        // runtime both clamp it to the position.
        let lots = shares.saturating_add(lot - 1) / lot;
        let intent = OrderIntent {
            key,
            timeframe: 0,
            kind: IntentKind::Exit,
            side,
            qty_lots: u32::try_from(lots).unwrap_or(u32::MAX),
            entry_price: 0.0,
            stop_loss: 0.0,
            target: 0.0,
            intent_id: 0,
            at_ist_secs: sec,
        };
        let bar = ClosedBar {
            key,
            frame_index: 0,
            frame_secs: 1,
            bucket_open_secs: sec,
            bucket_end_secs: end,
            open: price,
            high: price,
            low: price,
            close: price,
            volume: 0,
            tick_count: 0,
            last_tick_exchange_secs: trade_sec,
            last_tick_receipt_ns: receipt_ns,
            close_by: CloseBy::Clock,
            trigger_ns: self.now_ns,
            close_delay_ns: self
                .now_ns
                .saturating_sub(end.saturating_mul(NANOS_PER_SEC)),
        };
        if let Some(worst) = worst_paise {
            self.write_not_closed(&intent, &bar, shares, worst);
        } else {
            self.exits.refusal = None;
            self.decide(&intent, &bar);
            let held = self.exits.refusal.take().is_none();
            w.sent(i, sec, held);
        }
        self.exits.tag = None;
    }

    /// Whether `decide` would trust an exit decided on second `sec`: the same
    /// stretch and late-price checks, asked first so a wait of many seconds
    /// writes no rows. O(256).
    pub(super) fn trusts_second(&self, ki: u32, sec: i64) -> bool {
        let last = sec
            .saturating_add(2)
            .saturating_add(i64::from(self.fill_window_secs(true)));
        let late = self
            .late_bucket
            .get(ki as usize * self.frames_secs.len())
            .is_some_and(|r| r.contains(sec));
        !late
            && self
                .taints
                .taint_of_except(sec, last, Some(TaintReason::ChainStart))
                .is_none()
    }

    /// The position is still open and exits may no longer be sent: Decision,
    /// Reject and SquareOff rows with the shares left, valued at the worst
    /// price traded since its exit was owed. No order.
    fn write_not_closed(&mut self, intent: &OrderIntent, bar: &ClosedBar, shares: i64, worst: i64) {
        let Some(base) = self.base_event(intent, Some(bar), shares) else {
            return;
        };
        let mut reject = base.clone();
        reject.event = LiveOrderEventKind::Reject;
        reject.seq = 1;
        reject.remainder_qty = Some(shares);
        reject.reason = Some(REASON_NOT_CLOSED.to_owned());
        let mut row = reject.clone();
        row.event = LiveOrderEventKind::SquareOff;
        row.model_price_paise = Some(worst).filter(|w| *w > 0);
        self.push_out(ChainOutput::Event(Box::new(base)));
        self.push_out(ChainOutput::Event(Box::new(reject)));
        self.push_out(ChainOutput::Event(Box::new(row)));
    }
}
