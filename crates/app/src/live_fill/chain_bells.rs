//! The bells the paper chain rings for a recipe with a `session` block:
//!
//! * a candle time is finished for EVERY instrument
//!   ([`StrategyEngine::on_candle_end`]), traded or not, once the last candle
//!   of that time has been handed over, with how much of the list can be
//!   trusted;
//! * once a second the clock ([`StrategyEngine::on_clock`]), traded or not,
//!   the usual wait behind the wall clock; and
//! * the recipe's square-off: from its time every paper position this chain
//!   counts is closed, tried again until it is flat.
//!
//! It also gives the chain the recipe's candle grid: every size cut from
//! 09:15:00 and ended at 15:30:00, as brutex cuts them.
//!
//! A recipe without the block gets none of it and the chain is unchanged.
//! Nothing here blocks an exit: only entries are refused (after the last own
//! order time, at a candle end the list cannot be trusted for, from the
//! clock, or still held at the square-off).
//!
//! Where it differs from brutex: `spikefade` turns its OWN exit away from
//! 15:08:00 and waits for the 15:10:00 square-off. Here the exit goes out: no
//! check of tickvault's holds an exit back. The strategy crate itself applies
//! that rule when it decides.
//!
//! # Complexity
//!
//! Nothing per tick. Per pass: two compares while no bell is due. Per candle
//! end: O(instruments) for the coverage counts plus the engine's own ranking,
//! on the `tv-live-fill` thread, off the frame drain. Per second: O(1), and
//! from the square-off time O(instruments) reads of the position counts. No
//! allocation unless an order is asked for (its rows allocate).

use tickvault_trading::brutex_host::engine::{CandleEnd, Coverage};
use tickvault_trading::brutex_host::live_candles::ConfigError;
use tickvault_trading::brutex_host::session_grid::{
    CandleEndSchedule, DueEnd, LastCandle, SessionPlan, timeframe_secs,
};
use tickvault_trading::brutex_host::strike_rule::ContractRule;

use super::super::paper_rows;
use super::{
    BookClock, ChainOutput, ChainParams, ChainSetup, CloseBy, ClosedBar, InstrumentKey, IntentKind,
    LATE_FILL_TICKS_KEY, LiveCandleBook, LiveFillChain, LiveOrderEvent, LiveOrderEventKind,
    MAX_PENDING_ORDERS, NANOS_PER_SEC, OrderIntent, SECS_PER_DAY, Side, StrategyEngine,
    bucket_open, paise_to_rupees,
};

/// Refusal reason: an entry decided at or after the recipe's last own order.
pub(super) const REASON_AFTER_LAST_OWN_ORDER: &str = "after_last_own_order";
/// Refusal reason: an entry still held when the square-off time came.
pub(crate) const REASON_SQUARE_OFF_REACHED: &str = "square_off_reached";
/// Refusal reason: an entry decided at a candle end whose coverage is under
/// the recipe's floor.
const REASON_CANDLE_END_INCOMPLETE: &str = "candle_end_incomplete";
/// Refusal reason: an entry on an instrument with no candle at that end.
const REASON_NO_CANDLE: &str = "no_candle_at_end";
/// Refusal reason: an entry asked for by the clock, which only closes.
const REASON_CLOCK_ENTRY: &str = "clock_entry_unsupported";
/// Refusal reason: an exit on an instrument with no price yet today.
const REASON_NO_LAST_PRICE: &str = "no_last_price";

/// Candle times per size whose late prints are still counted.
const LATE_WINDOWS: usize = 4;
/// Unusable candle ends in a row that are reported.
const UNUSABLE_RUN: u32 = 3;
/// A wall clock this far behind the last ring was stepped back: ring again
/// instead of staying silent until it catches up.
const CLOCK_STEP_BACK_SECS: i64 = 5;
/// Seconds between two tries to square off a position whose closing order was
/// refused (a feed gap, a late price).
const SQUARE_OFF_RETRY_SECS: i64 = 15;
/// Seconds past the fill window before a square-off that did not close the
/// position is sent again.
const SQUARE_OFF_RESEND_MARGIN_SECS: i64 = 2;

/// Per chain and day; see the module docs.
#[derive(Debug)]
pub(super) struct SessionBells {
    plan: SessionPlan,
    schedule: CandleEndSchedule,
    wait_ns: i64,
    /// Candles handed to the engine since the last ring, per timeframe.
    handed: Vec<u32>,
    /// `(candle start, late prints)` of candles not yet rung, per timeframe.
    late: Vec<[(i64, u32); LATE_WINDOWS]>,
    /// The last second rung.
    last_clock_sec: i64,
    /// Per instrument: no square-off try before this second.
    square_off_next: Vec<i64>,
    unusable_run: u32,
}

impl SessionBells {
    /// The bells of `setup`'s day, or `None` for a recipe without a `session`
    /// block. A chain started mid-session rings from the first candle end not
    /// yet decided. Cold; the only allocations.
    ///
    /// # Errors
    /// The block is malformed, a candle size repeats, differs from its recipe
    /// label or does not fit the session.
    pub(super) fn from_setup(
        setup: &ChainSetup,
        wait_ms: u64,
        now_ist_ns: i64,
    ) -> Result<Option<Self>, String> {
        let Some(rules) = setup.recipe.session.as_ref() else {
            return Ok(None);
        };
        let plan = rules.plan().map_err(|e| e.to_string())?;
        let sizes = &setup.engine_frames_secs;
        let labels: Vec<Option<u32>> = setup
            .recipe
            .timeframes
            .iter()
            .map(|t| timeframe_secs(t))
            .collect();
        if labels.len() != sizes.len() || labels.iter().zip(sizes).any(|(l, s)| *l != Some(*s)) {
            return Err(format!(
                "candle sizes {sizes:?} s are not the recipe's {:?}",
                setup.recipe.timeframes
            ));
        }
        if (1..sizes.len()).any(|i| sizes[..i].contains(&sizes[i])) {
            return Err(format!("candle sizes {sizes:?} s repeat"));
        }
        // The book keeps its 1 s candles in front of every other size, while
        // the contract (and the approval replay) hand candles over in the
        // recipe's order.
        if sizes.iter().skip(1).any(|&s| s == 1) {
            return Err(format!(
                "candle sizes {sizes:?} s: the 1 s size must be listed first"
            ));
        }
        let wait_ns = i64::try_from(wait_ms)
            .unwrap_or(i64::MAX / 2)
            .saturating_mul(1_000_000);
        let decided = now_ist_ns.saturating_sub(wait_ns).div_euclid(NANOS_PER_SEC);
        let schedule = CandleEndSchedule::new(plan, sizes, setup.trading_day, decided)
            .map_err(|e| e.to_string())?;
        Ok(Some(Self {
            plan,
            schedule,
            wait_ns,
            handed: vec![0; sizes.len()],
            late: vec![[(i64::MIN, 0); LATE_WINDOWS]; sizes.len()],
            last_clock_sec: i64::MIN,
            square_off_next: vec![i64::MIN; setup.universe.len()],
            unusable_run: 0,
        }))
    }

    /// Whether a released strategy candle goes to the engine (a short last one
    /// may not), counting it for its candle end. O(1).
    pub(super) fn hand_over(&mut self, tf: u8, bar: &ClosedBar) -> bool {
        let len = bar.bucket_end_secs.saturating_sub(bar.bucket_open_secs);
        if self.plan.last_candle == LastCandle::Drop && len < i64::from(bar.frame_secs) {
            return false;
        }
        if let Some(n) = self.handed.get_mut(usize::from(tf)) {
            *n = n.saturating_add(1);
        }
        true
    }

    fn sod(secs: i64) -> i64 {
        secs.rem_euclid(SECS_PER_DAY)
    }

    /// Whether a decision at second `end_secs` is too late for a new order
    /// (brutex `cal::CUT_S`: at or after it). O(1).
    pub(super) fn past_last_own_order(&self, end_secs: i64) -> bool {
        Self::sod(end_secs) >= self.plan.last_own_order_sod
    }

    /// Whether the square-off time has come at `now_ist_ns`. O(1).
    pub(super) fn square_off_reached(&self, now_ist_ns: i64) -> bool {
        Self::sod(now_ist_ns.div_euclid(NANOS_PER_SEC)) >= self.plan.square_off_sod
    }

    /// The candle end due at `stream_ns` ending at or before `upto`. O(1)
    /// while none is, else O(candle sizes).
    fn take_due(&mut self, upto: i64, stream_ns: i64, clock: &BookClock) -> Option<DueEnd> {
        let end = self.schedule.next_end();
        if end > upto || end.saturating_mul(NANOS_PER_SEC) > stream_ns {
            return None;
        }
        let due = self.schedule.peek()?;
        if clock.release_ns(due.start_ist_secs, due.end_ist_secs) > stream_ns {
            return None;
        }
        self.schedule.pop()
    }

    /// The newest second whose usual wait is over by the wall, when it has not
    /// been rung and lies in the session (its close included). A feed running
    /// late can still owe prints of it. O(1).
    fn take_clock(&mut self, wall_ist_ns: i64) -> Option<i64> {
        let t = wall_ist_ns
            .saturating_sub(self.wait_ns)
            .div_euclid(NANOS_PER_SEC);
        if t <= self.last_clock_sec && self.last_clock_sec.saturating_sub(t) < CLOCK_STEP_BACK_SECS
        {
            return None;
        }
        if t < self.last_clock_sec {
            let back = self.last_clock_sec.saturating_sub(t);
            for next in &mut self.square_off_next {
                if *next != i64::MIN {
                    *next = next.saturating_sub(back);
                }
            }
        }
        self.last_clock_sec = t;
        let sod = Self::sod(t);
        (sod > self.plan.span.open_sod() && sod <= self.plan.span.close_sod()).then_some(t)
    }

    /// Late prints counted against the candle of `tf` starting at `start`,
    /// taken. O(1).
    fn take_late(&mut self, tf: u8, start: i64) -> u32 {
        self.late
            .get_mut(usize::from(tf))
            .and_then(|w| w.iter_mut().find(|(s, _)| *s == start))
            .map_or(0, |slot| core::mem::replace(slot, (i64::MIN, 0)).1)
    }

    /// One late print of the candle of `tf` starting at `start`. O(1).
    fn note_late(&mut self, tf: u8, start: i64) {
        let Some(w) = self.late.get_mut(usize::from(tf)) else {
            return;
        };
        if let Some((_, n)) = w.iter_mut().find(|(s, _)| *s == start) {
            *n = n.saturating_add(1);
        } else if let Some(oldest) = w.iter_mut().min_by_key(|(s, _)| *s)
            && oldest.0 < start
        {
            *oldest = (start, 1);
        }
    }
    /// The recipe's session open (seconds of day IST), matching the grid
    /// [`configure_book`] cuts candles on. O(1).
    pub(super) fn open_sod(&self) -> i64 {
        self.plan.span.open_sod()
    }

    #[cfg(test)]
    pub(super) fn take_clock_for_test(&mut self, wall_ist_ns: i64) -> Option<i64> {
        self.take_clock(wall_ist_ns)
    }

    #[cfg(test)]
    pub(super) fn set_square_off_next_for_test(&mut self, ki: usize, sec: i64) {
        if let Some(slot) = self.square_off_next.get_mut(ki) {
            *slot = sec;
        }
    }

    #[cfg(test)]
    pub(super) fn square_off_next_for_test(&self, ki: usize) -> Option<i64> {
        self.square_off_next.get(ki).copied()
    }
}

/// The candle book on the recipe's grid: from the session open with bells,
/// from midnight without. Cold.
pub(super) fn configure_book(
    bells: Option<&SessionBells>,
    keys: &[InstrumentKey],
    frames_secs: &[u32],
) -> Result<LiveCandleBook, ConfigError> {
    match bells {
        Some(b) => LiveCandleBook::configure_in_session(keys, frames_secs, b.plan.span),
        None => LiveCandleBook::configure(keys, frames_secs),
    }
}

/// The book clock that goes with [`configure_book`]. Cold.
pub(super) fn book_clock(
    bells: Option<&SessionBells>,
    frames_secs: &[u32],
    params: &ChainParams,
) -> BookClock {
    let Some(b) = bells else {
        return BookClock::new(frames_secs, params.wait_ms, params.open_wait_ms);
    };
    let mut ends: Vec<i64> = frames_secs
        .iter()
        .filter_map(|&f| b.plan.span.candle_at(b.plan.span.open_sod(), f))
        .map(|(_, end)| end)
        .collect();
    ends.sort_unstable();
    ends.dedup();
    BookClock::with_opening_ends_at(
        ends,
        b.plan.span.open_sod(),
        params.wait_ms,
        params.open_wait_ms,
    )
}

/// The coverage of a candle end as the reason text of its orders' rows.
fn coverage_note(c: &Coverage) -> String {
    format!(
        "trigger=candle_end;expected={};candles={};unheard={};heard_late={};volume_unknown={};\
         late_ticks={};gap={}",
        c.expected, c.candles, c.unheard, c.heard_late, c.volume_unknown, c.late_ticks, c.gap
    )
}

impl<E: StrategyEngine> LiveFillChain<E> {
    /// The start of the candle of book frame `fi` a late print at `secs`
    /// belonged to, counted against that candle's end. O(candle sizes) with
    /// bells (the late window scan is O(4)), O(1) without.
    pub(super) fn note_late_candle(&mut self, ki: u32, secs: i64, fi: usize) -> i64 {
        let size = self.frames_secs[fi];
        let in_list = !self.held_only(ki);
        let Some(b) = self.bells.as_mut() else {
            return bucket_open(secs, size);
        };
        let start = if size == 1 {
            secs
        } else {
            b.plan
                .span
                .candle_at(secs, size)
                .map_or(secs, |(start, _)| start)
        };
        if in_list && let Some(tf) = self.engine_tf.get(fi).copied().flatten() {
            b.note_late(tf, start);
        }
        start
    }

    /// Rings every candle end at or before `upto` whose candles have all left
    /// at `stream_ns`, earliest first, the lowest timeframe first when several
    /// end together. Two compares when none is due.
    pub(super) fn ring_candle_ends(&mut self, upto: i64, stream_ns: i64) {
        if self.awaiting_day_setup() {
            return;
        }
        while let Some(due) = self
            .bells
            .as_mut()
            .and_then(|b| b.take_due(upto, stream_ns, &self.clock))
        {
            self.ring_candle_end(due);
        }
    }

    /// Tells the engine one candle time is finished for everyone and decides
    /// what it asks for. O(instruments), see the module docs.
    fn ring_candle_end(&mut self, due: DueEnd) {
        let Some(coverage) = self.coverage_of(due) else {
            return;
        };
        let Some(b) = self.bells.as_mut() else {
            return;
        };
        let usable = !coverage.gap && coverage.trusted_bps() >= b.plan.min_coverage_bps;
        self.counters.candle_ends = self.counters.candle_ends.saturating_add(1);
        if usable {
            b.unusable_run = 0;
        } else {
            b.unusable_run = b.unusable_run.saturating_add(1);
            self.counters.candle_ends_unusable =
                self.counters.candle_ends_unusable.saturating_add(1);
            if b.unusable_run == UNUSABLE_RUN {
                self.counters.candle_end_unusable_runs =
                    self.counters.candle_end_unusable_runs.saturating_add(1);
            }
        }
        let end = CandleEnd {
            timeframe: due.timeframe,
            start_ist_secs: due.start_ist_secs,
            end_ist_secs: due.end_ist_secs,
            coverage,
            usable,
        };
        self.sink.clear();
        self.engine.on_candle_end(&end, &mut self.sink);
        for i in 0..self.sink.intents().len() {
            let intent = self.sink.intents()[i];
            self.slot = self.sink.owner(i);
            self.counters.intents = self.counters.intents.saturating_add(1);
            self.asked_by_strategy = true;
            self.decide_at_candle_end(&intent, self.sink.rule_of(i), &end);
            self.asked_by_strategy = false;
        }
        self.sink.clear();
    }

    /// How much of the list the candle end can be trusted for. The list is the
    /// engine's own: a contract that is only held (`new_holding`) can neither
    /// complete nor spoil a candle time. O(instruments).
    fn coverage_of(&mut self, due: DueEnd) -> Option<Coverage> {
        let b = self.bells.as_mut()?;
        let candles = b
            .handed
            .get_mut(usize::from(due.timeframe))
            .map_or(0, core::mem::take);
        let mut c = Coverage {
            expected: u32::try_from(self.engine_keys).unwrap_or(u32::MAX),
            candles,
            late_ticks: b.take_late(due.timeframe, due.start_ist_secs),
            gap: self
                .taints
                .taint_of(due.start_ist_secs, due.end_ist_secs)
                .is_some(),
            ..Coverage::default()
        };
        for (first, unknown) in self
            .first_seen_secs
            .iter()
            .zip(&self.volume_unknown)
            .take(self.engine_keys)
        {
            if *first == i64::MAX {
                c.unheard += 1;
            } else if *first > due.start_ist_secs {
                c.heard_late += 1;
            } else if *unknown {
                c.volume_unknown += 1;
            }
        }
        Some(c)
    }

    /// One intent of a candle end, on its instrument's own candle of that
    /// time. An entry needs a trusted list and a candle; an exit without one
    /// goes out on the last known price.
    fn decide_at_candle_end(
        &mut self,
        intent: &OrderIntent,
        rule: Option<ContractRule>,
        end: &CandleEnd,
    ) {
        self.trigger_note = Some(coverage_note(&end.coverage));
        let fi = self
            .engine_tf
            .iter()
            .position(|t| *t == Some(end.timeframe));
        let bar = fi.and_then(|fi| {
            // `released` is this pass's bars, sorted by (end, frame, key).
            let want = (end.end_ist_secs, fi, intent.key);
            self.released
                .binary_search_by_key(&want, |b| {
                    (b.bucket_end_secs, usize::from(b.frame_index), b.key)
                })
                .ok()
                .map(|i| self.released[i])
        });
        let entry = intent.kind != IntentKind::Exit;
        match bar {
            _ if entry && !end.usable => {
                self.refuse_unplaced(intent, bar.as_ref(), REASON_CANDLE_END_INCOMPLETE);
            }
            Some(bar) => match rule {
                Some(rule) => self.decide_by_rule(intent, rule, &bar),
                None => self.decide_strategy_order(intent, &bar),
            },
            None if entry => self.refuse_unplaced(intent, None, REASON_NO_CANDLE),
            None => self.exit_without_candle(intent, rule, end.end_ist_secs),
        }
        self.trigger_note = None;
    }

    /// Rings the clock for the newest waited-out second of the wall, and squares
    /// off from the recipe's time. One compare when the second was rung.
    pub(super) fn ring_clock(&mut self, wall_ist_ns: i64) {
        if self.awaiting_day_setup() {
            return;
        }
        let Some(t) = self.bells.as_mut().and_then(|b| b.take_clock(wall_ist_ns)) else {
            return;
        };
        self.sink.clear();
        self.engine.on_clock(t, &mut self.sink);
        for i in 0..self.sink.intents().len() {
            let intent = self.sink.intents()[i];
            self.counters.intents = self.counters.intents.saturating_add(1);
            self.slot = self.sink.owner(i);
            self.asked_by_strategy = true;
            self.trigger_note = Some("trigger=clock".to_owned());
            if intent.kind == IntentKind::Exit {
                self.exit_without_candle(&intent, self.sink.rule_of(i), t);
            } else {
                self.refuse_unplaced(&intent, None, REASON_CLOCK_ENTRY);
            }
            self.trigger_note = None;
            self.asked_by_strategy = false;
        }
        self.sink.clear();
        if self
            .bells
            .as_ref()
            .is_some_and(|b| SessionBells::sod(t) >= b.plan.square_off_sod)
        {
            self.square_off(t);
        }
    }

    /// A strategy exit at second `t` with no candle of its instrument. One
    /// that names its contract by rule closes what that rule opened, each on
    /// that contract's own last second, whatever the underlying did.
    fn exit_without_candle(&mut self, intent: &OrderIntent, rule: Option<ContractRule>, t: i64) {
        match rule {
            Some(rule) => {
                let bar = self.clock_bar(intent.key, t, 0.0, (t.saturating_sub(1), 0));
                self.decide_by_rule(intent, rule, &bar);
            }
            None => self.exit_on_last_price(intent, t),
        }
    }

    /// The one-second bar of an order that stands on no candle: `price`, no
    /// ticks. `last` is the second and receipt of the trade behind it. O(1).
    fn clock_bar(&self, key: InstrumentKey, t: i64, price: f64, last: (i64, i64)) -> ClosedBar {
        ClosedBar {
            key,
            frame_index: 0,
            frame_secs: 1,
            bucket_open_secs: t.saturating_sub(1),
            bucket_end_secs: t,
            open: price,
            high: price,
            low: price,
            close: price,
            volume: 0,
            tick_count: 0,
            last_tick_exchange_secs: last.0,
            last_tick_receipt_ns: last.1,
            close_by: CloseBy::Clock,
            trigger_ns: self.now_ns,
            close_delay_ns: self.now_ns.saturating_sub(t.saturating_mul(NANOS_PER_SEC)),
        }
    }

    /// An exit no candle stands behind, decided at second `t` on the
    /// instrument's last traded second, whose worse price is taken (its low to
    /// sell, its high to buy). It fills on the seconds from `t` like any other
    /// order, within its limit of that price, or not at all.
    fn exit_on_last_price(&mut self, intent: &OrderIntent, t: i64) {
        let last = self
            .key_index(&intent.key)
            .and_then(|ki| self.last_second.get(ki as usize).copied().flatten());
        let Some(last) = last else {
            self.refuse_unplaced(intent, None, REASON_NO_LAST_PRICE);
            return;
        };
        let price = paise_to_rupees(match intent.side {
            Side::Sell => last.bar.low_paise,
            Side::Buy => last.bar.high_paise,
        });
        let bar = self.clock_bar(intent.key, t, price, (last.bar.sec, last.receipt_ns));
        if self.asked_by_strategy {
            self.decide_strategy_order(intent, &bar);
        } else {
            // The square-off asks again by itself.
            self.decide(intent, &bar);
        }
    }

    /// Asks for one closing order per open paper position, each with a
    /// `square_off` row naming the planned and the actual second. Positions
    /// past the held-order room wait for the next second. O(instruments) plus
    /// the orders.
    fn square_off(&mut self, t: i64) {
        let resend = t
            .saturating_add(i64::from(self.params.max_fill_seconds.max(1)))
            .saturating_add(self.wait_ns().div_euclid(NANOS_PER_SEC))
            .saturating_add(SQUARE_OFF_RESEND_MARGIN_SECS);
        for ki in 0..self.net_shares.len() {
            let net = self.net_shares[ki];
            if net == 0
                || self
                    .bells
                    .as_ref()
                    .and_then(|b| b.square_off_next.get(ki))
                    .is_none_or(|next| *next > t)
            {
                continue;
            }
            if self.pending.held() >= MAX_PENDING_ORDERS {
                return;
            }
            let Some(key) = self.setup.universe.get(ki).copied() else {
                continue;
            };
            let lot = self.setup.contracts.get(&key).map_or(1, |c| c.lot_size);
            let lots = net.unsigned_abs().div_ceil(u64::from(lot.max(1)));
            let intent = OrderIntent {
                key,
                timeframe: 0,
                kind: IntentKind::Exit,
                side: if net > 0 { Side::Sell } else { Side::Buy },
                qty_lots: u32::try_from(lots).unwrap_or(u32::MAX),
                entry_price: 0.0,
                stop_loss: 0.0,
                target: 0.0,
                intent_id: 0,
                at_ist_secs: t,
            };
            self.counters.square_off_orders = self.counters.square_off_orders.saturating_add(1);
            self.trigger_note = Some("trigger=square_off".to_owned());
            let held_before = self.counters.held;
            let row_at = self.outbox.len();
            self.exit_on_last_price(&intent, t);
            self.trigger_note = None;
            self.push_square_off_row(row_at, t);
            let held = self.counters.held > held_before;
            if let Some(next) = self
                .bells
                .as_mut()
                .and_then(|b| b.square_off_next.get_mut(ki))
            {
                *next = if held {
                    resend
                } else {
                    t.saturating_add(SQUARE_OFF_RETRY_SECS)
                };
            }
        }
    }

    /// The Reject row of an entry whose fill was worked out only once the
    /// square-off time had come. Same shape as the feed-time gate's.
    pub(super) fn refuse_held_at_square_off(
        &mut self,
        base: LiveOrderEvent,
        qty: u64,
        model_paise: Option<i64>,
        late_fill_ticks: u32,
    ) {
        self.counters.refused = self.counters.refused.saturating_add(1);
        // Its strategy's book lets the order go (nothing while books are off).
        self.order_ended_unbooked(base.signal_id);
        let mut reject = base;
        reject.ts_ist_nanos = self.now_ns;
        reject.event = LiveOrderEventKind::Reject;
        reject.seq = 2;
        reject.remainder_qty = i64::try_from(qty).ok();
        reject.model_price_paise = model_paise;
        reject.reason = Some(match late_fill_ticks {
            0 => REASON_SQUARE_OFF_REACHED.to_owned(),
            l => format!("{REASON_SQUARE_OFF_REACHED};{LATE_FILL_TICKS_KEY}={l}"),
        });
        let _queued = self.push_finished(ChainOutput::Event(Box::new(reject)));
    }

    /// The `square_off` row of the order whose Decision row is at `row_at`: a
    /// copy of that row, so the order and its square-off share one signal id.
    /// `candle_end` is the second it was rung for, `ts` the actual one.
    fn push_square_off_row(&mut self, row_at: usize, t: i64) {
        let Some(ChainOutput::Event(decision)) = self.outbox.get(row_at) else {
            return;
        };
        let mut row = (**decision).clone();
        row.event = LiveOrderEventKind::SquareOff;
        let planned = self.bells.as_ref().map_or(0, |b| b.plan.square_off_sod);
        row.reason = Some(format!(
            "planned={};at={}",
            paper_rows::sod_text(planned),
            paper_rows::sod_text(SessionBells::sod(t))
        ));
        self.push_out(ChainOutput::Event(Box::new(row)));
    }
}

#[cfg(test)]
#[path = "chain_bells_tests.rs"]
mod tests;
