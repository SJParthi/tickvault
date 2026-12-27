//! The chain's side of a restart with a paper trade open (`[live_fill]
//! restart_safe`, OFF by default; see [`crate::restart_holding`]).
//!
//! With the switch off every hook returns at once and nothing changes. With
//! it on, a trade the order runtime handed over:
//!
//! * counts as held, so an exit can close it and its 1 s closes are marked;
//! * may be closed on a candle the restart cut short: only the stretch the
//!   start itself made untrusted is forgiven, a drop, gap or clock step still
//!   refuses, and the fill is priced from seconds after the decision;
//! * is watched against the stop and target its entry was decided with, on
//!   each traded second, and closed when one is passed, or from the exit
//!   watch's square-off time while that watch is on (it never saw the entry,
//!   so it does not know the trade);
//! * takes no second entry while it is open.
//!
//! An exit owed is sent through the chain's own `decide`, so it is priced,
//! clamped and written down like a strategy exit. It is asked again until the
//! trade is closed. A strategy exit is owed when it was refused (at the
//! decision or while its fill was worked out), when a `Finished::Filled` exit
//! could not be booked, or for the unfilled whole-lot remainder of a partial
//! fill (`restart_after_finished`).
//!
//! Cost: one atomic load per pass, one array read per traded second of any
//! instrument, and a few compares for a handed-over trade. Nothing per tick,
//! no lock and no allocation except when a message arrives and per order sent.

use std::sync::Arc;

use tickvault_common::error_code::ErrorCode;
use tickvault_common::sanitize::sanitize_ilp_symbol;
use tracing::{info, warn};

use super::*;
use crate::restart_holding::{
    EntryGate, Handback, HandbackMsg, HeldPosition, OwedWhy, REASON_HELD_ONLY,
    REASON_OTHER_VERSION, REASON_TRADE_OPEN, REASON_UNLISTED, REASON_WAITING, TradeLevels, Verdict,
    entry_note, exit_note, passed,
};

/// How long after a refused exit it is asked again, seconds.
const REFUSED_RETRY_SECS: i64 = 15;
const NO_TRADE: u32 = u32::MAX;

#[derive(Debug, Clone, Copy)]
struct Owed {
    why: OwedWhy,
    /// Shares that should remain.
    keep: i64,
}

/// One trade handed over at the start.
#[derive(Debug, Clone, Copy, Default)]
struct RestoredTrade {
    stop_paise: Option<i64>,
    target_paise: Option<i64>,
    owed: Option<Owed>,
    /// The earliest second the next exit may be asked for.
    not_before: i64,
    /// The lowest and highest price traded since the start: the levels can
    /// come later (the day's rows could not be read), and the database may
    /// not hold these prices yet (a spill file).
    range: (Option<i64>, Option<i64>),
}

impl RestoredTrade {
    /// Owes an exit down to `keep` shares. The one that leaves the least
    /// stands, so a part exit never replaces a passed stop.
    fn owe(&mut self, why: OwedWhy, keep: i64) {
        if self.owed.is_none_or(|o| keep < o.keep) {
            self.owed = Some(Owed { why, keep });
        }
    }
}

/// The chain's restart state. Empty unless enabled.
#[derive(Debug, Default)]
pub(super) struct RestartLink {
    handback: Option<Arc<Handback>>,
    seen: u64,
    gate: EntryGate,
    /// Kept over a later verdict: a held contract nothing prices, or a trade
    /// of another recipe version.
    sticky: Option<&'static str>,
    /// Per instrument: its place in `trades`, or [`NO_TRADE`].
    slot: Vec<u32>,
    trades: Vec<RestoredTrade>,
    /// Set while an owed exit goes through `decide`.
    sending: Option<OwedWhy>,
}

impl RestartLink {
    fn trade_index(&self, ki: u32) -> Option<usize> {
        let s = self.slot.get(ki as usize).copied()?;
        (s != NO_TRADE).then_some(s as usize)
    }

    /// Shares that remain after the exit already owed on `ki`. O(1).
    pub(super) fn owed_keep(&self, ki: u32) -> Option<i64> {
        let i = self.trade_index(ki)?;
        self.trades.get(i)?.owed.map(|o| o.keep)
    }

    /// Whether `ki` holds a trade from before the start. O(1).
    pub(super) fn holds(&self, ki: u32) -> bool {
        self.trade_index(ki).is_some()
    }

    /// Whether the switch is on.
    pub(super) fn enabled(&self) -> bool {
        self.handback.is_some()
    }

    /// Whether the exit being decided is one a handed-over trade owes. O(1).
    pub(super) fn is_sending(&self) -> bool {
        self.sending.is_some()
    }

    /// The Decision row's note; `None` with the switch off. Allocates, per
    /// order.
    pub(super) fn note(&self, intent: &OrderIntent) -> Option<String> {
        self.handback.as_ref()?;
        Some(match intent.kind {
            IntentKind::Entry => entry_note(intent.stop_loss, intent.target, intent.intent_id),
            IntentKind::Exit => exit_note(self.sending, intent.intent_id),
        })
    }

    /// A new trading day: yesterday's trades are gone with the book's reset.
    pub(super) fn clear(&mut self) {
        self.slot.iter_mut().for_each(|s| *s = NO_TRADE);
        self.trades.clear();
    }
}

impl<E: StrategyEngine> LiveFillChain<E> {
    /// Turns the switch on: entries wait for the runtime's check. Cold,
    /// before the first tick.
    pub fn enable_restart(&mut self, handback: Arc<Handback>) {
        self.restart = RestartLink {
            handback: Some(handback),
            gate: EntryGate::Refuse(REASON_WAITING),
            slot: vec![NO_TRADE; self.net_shares.len()],
            ..RestartLink::default()
        };
    }

    /// Whether `ki` is watched only because it is held (`new_holding`): the
    /// engine never sees it. One compare.
    pub(super) fn held_only(&self, ki: u32) -> bool {
        ki as usize >= self.engine_keys
    }

    /// How many of the setup's contracts are the engine's own list; the rest
    /// (at its end) are only held. O(1).
    pub(crate) fn engine_key_count(&self) -> usize {
        self.engine_keys
    }

    /// Reads what the order runtime handed over since the last pass. One
    /// atomic load when nothing did.
    pub fn apply_handback(&mut self) {
        let Some(h) = self.restart.handback.as_ref() else {
            return;
        };
        let pushed = h.pushed();
        if pushed == self.restart.seen {
            return;
        }
        let messages = h.take();
        self.restart.seen = pushed;
        for m in messages {
            match m {
                HandbackMsg::Positions(held) => self.take_positions(&held),
                HandbackMsg::Verdict(v) => self.take_verdict(&v),
            }
        }
    }

    fn take_positions(&mut self, held: &[HeldPosition]) {
        self.restart.clear();
        self.restart.sticky = None;
        self.restart.gate = EntryGate::Refuse(REASON_WAITING);
        // The restored book is the whole book: what it does not name is flat.
        for (n, i) in self.net_shares.iter_mut().zip(&self.inflight) {
            *n = *i;
        }
        for p in held {
            let Some(ki) = self.key_index(&p.key) else {
                self.restart.sticky = Some(REASON_UNLISTED);
                warn!(
                    code = ErrorCode::OrderReady01GateRefused.code_str(),
                    source = "restart_trade_not_listed",
                    security_id = p.key.security_id,
                    segment = p.key.exchange_segment,
                    shares = p.net_shares,
                    "live paper fill chain: a held contract is not in today's list, so it can \
                     be neither priced nor closed here; no new entry goes out (paper only)"
                );
                continue;
            };
            let k = ki as usize;
            // As a position report: the runtime's shares plus what is still
            // on its way there.
            self.net_shares[k] = p.net_shares.saturating_add(self.inflight[k]);
            self.traded_today[k] = true;
            self.restart.slot[k] = u32::try_from(self.restart.trades.len()).unwrap_or(NO_TRADE);
            self.restart.trades.push(RestoredTrade::default());
        }
        self.settle_books_with(held);
        if !held.is_empty() {
            info!(
                held = held.len(),
                "live paper fill chain: open paper trades handed over after the start"
            );
        }
    }

    /// The strategies' books (`[strategy_books]`) saved their own positions.
    /// One the runtime no longer holds would stay theirs for the day: the
    /// chain refuses to close what it counts as flat, so no answer ever comes
    /// back. Each is settled with the runtime's count now. Cold.
    fn settle_books_with(&mut self, held: &[HeldPosition]) {
        let Some(b) = self.books.as_deref() else {
            return;
        };
        let mut counts: Vec<(u32, i64)> = b
            .positions()
            .map(|(ki, _)| (ki, 0))
            .filter(|(ki, _)| !held.iter().any(|p| self.key_index(&p.key) == Some(*ki)))
            .collect();
        counts.extend(
            held.iter()
                .filter_map(|p| Some((self.key_index(&p.key)?, p.net_shares))),
        );
        let now_ns = self.now_ns;
        if let Some(b) = self.books.as_deref_mut() {
            for (ki, shares) in counts {
                b.on_count(ki, shares, now_ns);
            }
        }
    }

    fn take_verdict(&mut self, v: &Verdict) {
        let mut other_version = false;
        for l in &v.trades {
            let Some((ki, i)) = self
                .key_index(&l.key)
                .and_then(|ki| Some((ki, self.restart.trade_index(ki)?)))
            else {
                continue;
            };
            let net = self.net_shares[ki as usize];
            if let Some((name, version)) = l.opened_by.as_ref() {
                other_version |= !self.runs_recipe(name, *version);
            }
            self.learn_contract(l, v.gate != EntryGate::Refuse(REASON_WAITING));
            if let Some((underlying, rule)) = l.by_rule {
                self.restore_rule_leg(underlying, rule, l.key);
            }
            let Some(t) = self.restart.trades.get_mut(i) else {
                continue;
            };
            t.stop_paise = l.stop_paise.or(t.stop_paise);
            t.target_paise = l.target_paise.or(t.target_paise);
            if let Some((why, keep)) = l.owed {
                t.owe(why, keep);
            }
            if net != 0
                && let Some(why) = passed(net > 0, (t.stop_paise, t.target_paise), t.range)
            {
                t.owe(why.missed(), 0);
            }
        }
        if other_version && self.restart.sticky.is_none() {
            self.restart.sticky = Some(REASON_OTHER_VERSION);
            warn!(
                code = ErrorCode::OrderReady01GateRefused.code_str(),
                source = "restart_trade_of_other_version",
                "live paper fill chain: an open paper trade was opened by another recipe or \
                 version than the one loaded now; no new entry goes out today (paper only)"
            );
        }
        self.restart.gate = v.gate;
    }

    /// Whether a strategy of this name and version runs here: any of the
    /// strategies with a book of their own, else the one recipe. `name` is as
    /// the table stores it. Cold, once per handed-over trade.
    fn runs_recipe(&self, name: &str, version: i64) -> bool {
        let is = |n: &str, v: u32| sanitize_ilp_symbol(n) == name && i64::from(v) == version;
        match self.books.as_deref() {
            Some(b) => (0..MAX_STRATEGIES)
                .filter_map(|s| b.recipe_of(u8::try_from(s).ok()?))
                .any(|(n, v)| is(n, v)),
            None => is(&self.setup.recipe.name, self.setup.recipe.version),
        }
    }

    /// A held contract outside today's list has no tick or lot size here, and
    /// an order without them is refused: takes the ones its entry was priced
    /// with. Without those it cannot be closed, which is logged (`log`). Cold.
    fn learn_contract(&mut self, l: &TradeLevels, log: bool) {
        if self.setup.contracts.contains_key(&l.key) {
            return;
        }
        if let Some(c) = l.contract.as_ref() {
            self.setup.contracts.insert(
                l.key,
                ContractSpec {
                    tick_paise: c.tick_paise,
                    lot_size: c.lot_size,
                    symbol: c.symbol.clone(),
                },
            );
        } else if log {
            warn!(
                code = ErrorCode::OrderReady01GateRefused.code_str(),
                source = "restart_trade_without_contract",
                security_id = l.key.security_id,
                segment = l.key.exchange_segment,
                "live paper fill chain: neither today's list nor the entry's row gives a held \
                 contract's tick and lot size, so it cannot be closed here (paper only)"
            );
        }
    }

    /// Why a new entry on `key` may not go out, or `None`. Never asked for an
    /// exit. O(1).
    pub(super) fn restart_entry_refusal(&self, key: &InstrumentKey) -> Option<&'static str> {
        self.restart.handback.as_ref()?;
        if let Some(why) = self.restart.sticky {
            return Some(why);
        }
        if let EntryGate::Refuse(why) = self.restart.gate {
            return Some(why);
        }
        let ki = self.key_index(key)?;
        if self.held_only(ki) {
            return Some(REASON_HELD_ONLY);
        }
        self.restart.holds(ki).then_some(REASON_TRADE_OPEN)
    }

    /// Whether `intent` closes a trade handed over at the start: the stretch
    /// that start made untrusted does not hold it back. O(1).
    pub(super) fn closes_restored(&self, intent: &OrderIntent) -> bool {
        intent.kind == IntentKind::Exit
            && !self.restart.trades.is_empty()
            && self
                .key_index(&intent.key)
                .is_some_and(|ki| self.restart.holds(ki))
    }

    /// A traded second of `ki`: judges a handed-over trade's levels and asks
    /// for the exit it owes. One array read for every other instrument.
    pub(super) fn restart_on_second(&mut self, ki: u32, sb: &SecondBar, bar: &ClosedBar) {
        let Some(i) = self.restart.trade_index(ki) else {
            return;
        };
        let k = ki as usize;
        let net = self.net_shares[k];
        let busy = self.inflight[k] != 0 || self.pending.has_held(ki);
        let squares_off = self.exits.config().is_some_and(|c| {
            bar.bucket_end_secs.rem_euclid(SECS_PER_DAY) >= i64::from(c.square_off_secs_of_day_ist)
        });
        if net == 0 {
            if !busy {
                self.restart.slot[k] = NO_TRADE;
            }
            return;
        }
        let Some(t) = self.restart.trades.get_mut(i) else {
            return;
        };
        let (low, high) = t.range;
        t.range = (
            Some(low.map_or(sb.low_paise, |l| l.min(sb.low_paise))),
            Some(high.map_or(sb.high_paise, |h| h.max(sb.high_paise))),
        );
        if let Some(why) = passed(
            net > 0,
            (t.stop_paise, t.target_paise),
            (Some(sb.low_paise), Some(sb.high_paise)),
        ) {
            t.owe(why, 0);
        }
        if squares_off {
            t.owe(OwedWhy::SquareOff, 0);
        }
        let Some(owed) = t.owed else {
            return;
        };
        let left = net.saturating_abs().saturating_sub(owed.keep);
        if left <= 0 {
            t.owed = None;
            return;
        }
        if busy
            || bar.bucket_open_secs < t.not_before
            || !self.bar_in_day_session(bar.bucket_open_secs, bar.bucket_end_secs)
            || self.awaiting_day_setup()
        {
            return;
        }
        let Some(spec) = self.setup.contracts.get(&bar.key) else {
            // Logged in `learn_contract`; asking would only repeat it.
            return;
        };
        let lot = i64::from(spec.lot_size.max(1));
        let intent = OrderIntent {
            key: bar.key,
            timeframe: 0,
            kind: IntentKind::Exit,
            side: if net > 0 { Side::Sell } else { Side::Buy },
            // At least one lot; `decide` and the runtime cut it to what is held.
            qty_lots: u32::try_from(left / lot).unwrap_or(u32::MAX).max(1),
            entry_price: 0.0,
            stop_loss: 0.0,
            target: 0.0,
            intent_id: 0,
            at_ist_secs: bar.bucket_end_secs,
        };
        self.counters.intents = self.counters.intents.saturating_add(1);
        let held_before = self.counters.held;
        self.restart.sending = Some(owed.why);
        self.decide(&intent, bar);
        self.restart.sending = None;
        let wait = if self.counters.held == held_before {
            REFUSED_RETRY_SECS
        } else {
            i64::from(self.params.max_fill_seconds.max(1))
        };
        if let Some(t) = self.restart.trades.get_mut(i) {
            t.not_before = bar.bucket_open_secs.saturating_add(wait);
        }
    }

    /// After a strategy intent went through `decide`: an exit of a
    /// handed-over trade that was refused is owed, because the strategy asks
    /// once and then believes it is flat. O(1).
    pub(super) fn restart_after_decide(&mut self, intent: &OrderIntent, held_before: u64) {
        if intent.kind != IntentKind::Exit || self.counters.held != held_before {
            return;
        }
        let Some(ki) = self.key_index(&intent.key) else {
            return;
        };
        let lot = self
            .setup
            .contracts
            .get(&intent.key)
            .map_or(0, |c| i64::from(c.lot_size));
        self.owe_refused(
            ki,
            intent.side,
            i64::from(intent.qty_lots).saturating_mul(lot),
        );
    }

    /// The same for an exit refused after it was held (a late price, a dropped
    /// tick or gap in its fill window, a fill model refusal) OR a
    /// `Finished::Filled` exit whose whole-lot fill fell short of `order.qty`
    /// (zero or partial fill). Runs before `net_shares` is reduced, so passing
    /// `order.qty` sets `keep = |net_before| - order.qty` and leaves the exact
    /// unfilled remainder owed once `filled_whole` is deducted. O(1).
    pub(super) fn restart_after_finished(&mut self, done: &Finished<OrderMeta>) {
        if self.restart.trades.is_empty() {
            return;
        }
        let (order, filled_whole) = match done {
            Finished::LatePrice { order }
            | Finished::LateFillPrice { order }
            | Finished::Tainted { order, .. }
            | Finished::Refused { order, .. } => (order, 0),
            Finished::Filled { order, summary, .. } => {
                let lot = u64::from(order.meta.lot_size.max(1));
                (order, (summary.filled_qty / lot) * lot)
            }
        };
        if order.reduce_only && filled_whole < order.qty {
            let qty = i64::try_from(order.qty).unwrap_or(i64::MAX);
            self.owe_refused(order.key_index, order.side, qty);
        }
    }

    /// Re-owes a handed-over trade's exit when a `Finished::Filled` order
    /// could not be booked (outbox overflow or unknown exchange segment)
    /// before `net_shares` was reduced. O(1).
    pub(super) fn restart_owe_unbooked_exit(
        &mut self,
        ki: u32,
        side: Side,
        qty: u64,
        reduce_only: bool,
    ) {
        if !self.restart.trades.is_empty() && reduce_only {
            let qty_i = i64::try_from(qty).unwrap_or(i64::MAX);
            self.owe_refused(ki, side, qty_i);
        }
    }

    /// Owes `qty` shares of a refused exit of a handed-over trade. O(1).
    fn owe_refused(&mut self, ki: u32, side: Side, qty: i64) {
        let Some(i) = self.restart.trade_index(ki) else {
            return;
        };
        let net = self.net_shares[ki as usize];
        let closes = match side {
            Side::Sell => net > 0,
            Side::Buy => net < 0,
        };
        if !closes || qty <= 0 {
            return;
        }
        if let Some(t) = self.restart.trades.get_mut(i) {
            t.owe(
                OwedWhy::StrategyExit,
                net.saturating_abs().saturating_sub(qty).max(0),
            );
        }
    }
}
