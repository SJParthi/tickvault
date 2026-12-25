//! The market-wide halt inside the paper chain (`[market_halt]
//! guard_paper_orders`, default off).
//!
//! * A new ENTRY is refused while the market is not open, and on a candle
//!   that shares a second with a halt of today; a held entry is refused when
//!   its fill is worked out in a halt.
//! * An EXIT is never refused by a halt. One that could not be placed, or
//!   filled short, on a stretch that touches a halt is OWED: it goes out once
//!   more, on the instrument's first 1 s candle after trading is back, at
//!   that candle's price, for what it left and never more than the position
//!   the chain holds then. If the day is closed instead, it is recorded as
//!   [`REASON_CLOSED_WITH_POSITION`] and the position stays as it is.
//!
//! The strategy is not asked again: this only finishes an exit it already
//! asked for. If it asks a second time by itself both go out, and the
//! runtime's own clamp keeps them inside the position. An exit the exit watch
//! or the restart follower asks for again is left to them, and one exit caught
//! more than once is owed once, so the first candle after a halt never fills
//! the held book with copies of the same exit.
//!
//! Cost with the guard off: one atomic load per order decision or finish and
//! one empty-list check per 1 s candle and per pass. With it on: O(8) per
//! decision, and O(owed ≤ 64) per 1 s candle only while something is owed.

use std::collections::VecDeque;

use tickvault_common::market_halt::{HaltState, HaltSwitch, REASON_HALT_CANDLE};

use super::*;

/// Reason on the row of an owed exit when the market closed for the day.
pub const REASON_CLOSED_WITH_POSITION: &str = "market_closed_position_open";
/// Exits remembered at once. Past it the oldest is dropped.
const MAX_OWED_EXITS: usize = MAX_PENDING_ORDERS;

/// Whether `reason` (a Reject row's, up to its first `;`) is a halt refusal
/// of an entry.
#[must_use]
pub fn is_halt_refusal(reason: &str) -> bool {
    reason == REASON_HALT_CANDLE
        || HaltState::ALL
            .iter()
            .any(|s| s.entry_refusal() == Some(reason))
}

/// An exit that did not close what it asked for.
#[derive(Debug, Clone, Copy)]
struct OwedExit {
    ki: u32,
    /// What is left of it, in lots.
    intent: OrderIntent,
    /// The decision candle's open to the moment it failed, IST seconds.
    from: i64,
    to: i64,
}

/// The chain's halt state.
#[derive(Debug)]
pub(super) struct HaltGate {
    switch: &'static HaltSwitch,
    owed: VecDeque<OwedExit>,
    /// The IST day `owed` belongs to.
    day: i64,
}

impl HaltGate {
    /// Reads the process-wide switch. Sizes its list once.
    pub(super) fn new(day: i64) -> Self {
        Self {
            switch: crate::market_halt::default_switch(),
            owed: VecDeque::with_capacity(MAX_OWED_EXITS),
            day,
        }
    }

    fn owe(&mut self, day: i64, exit: OwedExit) {
        if day != self.day {
            self.owed.clear();
            self.day = day;
        }
        let same = self.owed.iter().position(|o| {
            o.ki == exit.ki
                && o.intent.side == exit.intent.side
                && o.intent.intent_id == exit.intent.intent_id
        });
        if let Some(i) = same {
            // The same exit caught again: only what is left of it now counts.
            let first = self.owed[i];
            if exit.intent.qty_lots == 0 {
                self.owed.swap_remove_back(i);
            } else {
                self.owed[i] = OwedExit {
                    from: first.from.min(exit.from),
                    to: first.to.max(exit.to),
                    ..exit
                };
            }
            return;
        }
        if exit.intent.qty_lots == 0 {
            return;
        }
        if self.owed.len() >= MAX_OWED_EXITS {
            self.owed.pop_front();
        }
        self.owed.push_back(exit);
    }
}

impl<E: StrategyEngine> LiveFillChain<E> {
    /// The chain's halt switch (tests publish into it).
    #[cfg(test)]
    pub(super) fn halt_switch(&self) -> &'static HaltSwitch {
        self.halt.switch
    }

    /// Exits waiting for the market to open again.
    #[cfg(test)]
    pub(super) fn owed_exits(&self) -> usize {
        self.halt.owed.len()
    }

    /// Lots of the newest owed exit; forgets every one.
    #[cfg(test)]
    pub(super) fn take_owed_lots(&mut self) -> Option<u32> {
        let left = self.halt.owed.back().map(|o| o.intent.qty_lots);
        self.halt.owed.clear();
        left
    }

    fn now_secs(&self) -> i64 {
        self.now_ns.div_euclid(NANOS_PER_SEC)
    }

    /// Why a halt refuses a new entry decided on `[open, end)`. The caller
    /// asks for entries only. O(8).
    pub(super) fn halt_refuses_entry(&self, open: i64, end: i64) -> Option<&'static str> {
        self.halt.switch.entry_refusal(self.now_secs(), open, end)
    }

    /// The Reject row of a held entry a halt stopped: the same shape as the
    /// feed-time refusal beside it, so the daily re-pricing reads both alike.
    pub(super) fn refuse_held_entry_in_halt(
        &mut self,
        mut reject: LiveOrderEvent,
        qty: u64,
        model_price_paise: Option<i64>,
        late_fill_ticks: u32,
        why: &str,
    ) {
        self.counters.refused = self.counters.refused.saturating_add(1);
        // Its strategy's book lets the order go (nothing while books are off).
        self.order_ended_unbooked(reject.signal_id);
        reject.ts_ist_nanos = self.now_ns;
        reject.event = LiveOrderEventKind::Reject;
        reject.seq = 2;
        reject.remainder_qty = i64::try_from(qty).ok();
        reject.model_price_paise = model_price_paise;
        reject.reason = Some(match late_fill_ticks {
            0 => why.to_owned(),
            l => format!("{why};{LATE_FILL_TICKS_KEY}={l}"),
        });
        let _queued = self.push_finished(ChainOutput::Event(Box::new(reject)));
    }

    /// Remembers an exit `decide` refused (`refused` = the counter before it)
    /// while a position is open. A refusal for want of a position, of an
    /// entry, or with the guard off leaves nothing behind.
    pub(super) fn owe_refused_exit(&mut self, intent: &OrderIntent, bar: &ClosedBar, refused: u64) {
        if intent.kind != IntentKind::Exit
            || self.counters.refused == refused
            || intent.key != bar.key
            || !self.halt.switch.guards_orders()
        {
            return;
        }
        let Some(ki) = self.key_index(&bar.key) else {
            return;
        };
        let net = self.net_shares[ki as usize].saturating_abs();
        if net == 0 {
            return;
        }
        let lot = self
            .setup
            .contracts
            .get(&bar.key)
            .map_or(1, |c| i64::from(c.lot_size.max(1)));
        let keep = net.saturating_sub(i64::from(intent.qty_lots).saturating_mul(lot));
        if self.followed_down_to(ki, keep.max(0)) {
            return;
        }
        let owed = OwedExit {
            ki,
            intent: *intent,
            from: bar.bucket_open_secs,
            to: self.now_secs().max(bar.bucket_end_secs),
        };
        self.halt.owe(self.day, owed);
    }

    /// Remembers what a finished exit left unfilled, unless another follower
    /// asks for it again. Called after they heard of it and before the
    /// finished order is turned into its rows.
    pub(super) fn owe_unfilled_exit(&mut self, done: &Finished<OrderMeta>) {
        if !self.halt.switch.guards_orders() {
            return;
        }
        let (order, filled) = match done {
            Finished::LatePrice { order }
            | Finished::LateFillPrice { order }
            | Finished::Tainted { order, .. }
            | Finished::Refused { order, .. } => (order, 0),
            Finished::Filled { order, summary, .. } => (order, summary.filled_qty),
        };
        if !order.meta.exit {
            return;
        }
        let lot = u64::from(order.meta.lot_size.max(1));
        // Whole lots: the same rounding the Execute uses for what it filled.
        let left = (order.qty / lot).saturating_sub(filled / lot);
        let net = self
            .net_shares
            .get(order.key_index as usize)
            .copied()
            .unwrap_or(0)
            .saturating_abs();
        let keep = net.saturating_sub(i64::try_from(order.qty).unwrap_or(i64::MAX));
        if left > 0 && self.followed_down_to(order.key_index, keep.max(0)) {
            return;
        }
        let mut intent = order.meta.intent;
        intent.qty_lots = u32::try_from(left).unwrap_or(u32::MAX);
        let owed = OwedExit {
            ki: order.key_index,
            intent,
            from: order.candle_open_secs,
            to: self.now_secs().max(order.candle_end_secs),
        };
        self.halt.owe(self.day, owed);
    }

    /// A released 1 s candle: the first one after the halt carries the
    /// instrument's owed exits, each exactly once.
    pub(super) fn send_owed_exits(&mut self, bar: &ClosedBar) {
        if self.halt.owed.is_empty()
            || !self.bar_in_day_session(bar.bucket_open_secs, bar.bucket_end_secs)
        {
            return;
        }
        let Some(ki) = self.key_index(&bar.key) else {
            return;
        };
        // `unknown` does not hold an exit back: the windows below say when the
        // halt ended, and an exit never waits for the rule table.
        if matches!(
            self.halt.switch.state_at(self.now_secs()),
            HaltState::Suspected | HaltState::Halted | HaltState::Reopening | HaltState::Closed
        ) {
            return;
        }
        let horizon_end = bar
            .bucket_end_secs
            .saturating_add(i64::from(self.params.max_fill_seconds.max(1)));
        let clean = self
            .taints
            .taint_of(bar.bucket_open_secs, horizon_end.saturating_add(1))
            .is_none()
            // Frame 0 is the 1 s frame: a second that took a late price is
            // refused by `decide`, and the exit would be spent on it.
            && !self.late_bucket[ki as usize * self.frames_secs.len()]
                .contains(bar.bucket_open_secs);
        let mut i = 0;
        while i < self.halt.owed.len() {
            let o = self.halt.owed[i];
            if o.ki != ki {
                i += 1;
                continue;
            }
            // The last second of the halts this exit was caught by. An open
            // window here means the watcher is a step behind: wait.
            let mut end: Option<i64> = None;
            let mut still_open = false;
            for w in self.halt.switch.halt_windows(self.day) {
                if w.overlaps(o.from, o.to) {
                    still_open |= w.to.is_none();
                    end = end.max(w.to);
                }
            }
            if still_open {
                i += 1;
                continue;
            }
            // It failed for a reason that is no halt, or the position is gone.
            let Some(end) = end.filter(|_| self.net_shares[ki as usize] != 0) else {
                self.halt.owed.swap_remove_back(i);
                continue;
            };
            if bar.bucket_open_secs < end || !clean {
                i += 1;
                continue;
            }
            self.halt.owed.swap_remove_back(i);
            self.decide(&o.intent, bar);
        }
    }

    /// Once per pass: nothing unless exits are owed and the market closed for
    /// the day. Each then gets its rows, once, and the position stays open.
    pub(super) fn settle_owed_exits_at_close(&mut self) {
        if self.halt.owed.is_empty()
            || self.halt.switch.state_at(self.now_secs()) != HaltState::Closed
        {
            return;
        }
        while let Some(o) = self.halt.owed.pop_back() {
            if self.halt.day == self.day && self.net_shares[o.ki as usize] != 0 {
                self.refuse_unplaced(&o.intent, None, REASON_CLOSED_WITH_POSITION);
            }
        }
    }
}
