//! A separate position book, score and stop for each paper strategy.
//!
//! The chain keeps one position per contract and the order runtime keeps
//! another; neither knows which strategy opened it. This book does. Rules:
//!
//! * **One owner per contract.** While a strategy holds a contract, or has an
//!   order for it on the way, no other strategy may open it. With two or more
//!   strategies loaded the same goes for another strike of the same
//!   underlying, expiry and call/put. brutex refuses the same two cases
//!   (`contract_open`, `same_side_dup`: `spikefade/src/acct.rs`, `step`).
//!   Difference: brutex refuses them inside one strategy too; here a
//!   strategy's own second trade stays its own decision.
//! * **Nobody closes another's trade.** An exit from a strategy that does not
//!   own the contract is refused. An exit from the owner, or for a position
//!   whose owner nobody knows, always passes. No stop below touches an exit.
//! * **Each strategy has its own score** (money made by closed lots plus the
//!   open lots at the last 1 s close) and its own daily loss limit. At the
//!   limit it opens nothing more until the next day; the others go on.
//! * **Unknown refuses.** No limit set, an unreadable or unsaved book, a book
//!   that does not add up to the order runtime's own count: no new entry.
//! * **Every order gets one answer** ([`OrderNotice`]), taken from what the
//!   order runtime really booked, never from the chain's estimate.
//!
//! The score is BEFORE charges: tickvault has no charge figure on the paper
//! fill yet, so a strategy's real loss is larger than the one judged here. It
//! counts each fill at the order's average price, which the fill model gives
//! in whole paise per share, rounded against us.
//!
//! Because one contract has one owner, the runtime's own "never close more
//! than is held" check is also a check against that owner's lots.
//!
//! # Cost
//!
//! Nothing per tick. Per 1 s close of a contract traded today: one array
//! update, O(1). Per order: a few array reads and one hash probe, O(1), plus
//! one scan of the positions held when a contract is let go, and one copy of
//! the books for the disk per booked order, both O(positions held). Every
//! table is sized once from the day's contract list.

use std::collections::HashMap;

use tickvault_common::error_code::ErrorCode;
use tickvault_common::strategy_books_config::MAX_STRATEGIES;
use tickvault_common::types::ExchangeSegment;
use tickvault_trading::brutex_host::InstrumentKey;
use tickvault_trading::brutex_host::engine::{
    IntentKind, OrderIntent, OrderNotice, OrderOutcome, Side,
};
use tracing::{info, warn};

use super::fill_window::MAX_PENDING_ORDERS;
use super::strategy_books_state::{BooksWriter, SavedBooks, SavedHolding, SavedStrategy};

/// Entries one strategy may have waiting for their fill at once. Four busy
/// strategies then still leave slots for exits.
pub const MAX_HELD_ENTRIES: u32 = 12;
const _: () = assert!(MAX_HELD_ENTRIES as usize * MAX_STRATEGIES < MAX_PENDING_ORDERS);

/// Another strategy holds this contract.
pub const REASON_HELD_BY_OTHER: &str = "contract_held_by_other_strategy";
/// Another strategy holds the same underlying, expiry and call/put.
pub const REASON_SAME_SIDE_HELD: &str = "same_side_held_by_other_strategy";
/// The paper book holds this contract and nobody knows for which strategy.
pub const REASON_HELD_UNKNOWN: &str = "contract_held_owner_unknown";
/// Two strategies run and this contract's underlying or expiry is unreadable.
pub const REASON_FACTS_UNKNOWN: &str = "contract_facts_unknown";
/// This strategy already has [`MAX_HELD_ENTRIES`] entries waiting.
pub const REASON_ENTRY_QUOTA: &str = "strategy_entry_quota";
/// The last save of the books failed.
pub const REASON_NOT_SAVED: &str = "strategy_book_not_saved";
/// An exit for a contract another strategy owns.
pub const REASON_EXIT_OF_OTHER: &str = "exit_of_other_strategy";
/// The intent came from a strategy or for a contract the book does not know.
pub const REASON_NOT_IN_BOOK: &str = "strategy_or_contract_not_in_book";

const NO_OWNER: u8 = u8::MAX;
const NO_GROUP: u32 = u32::MAX;
const UNKNOWN_GROUP: u32 = u32::MAX - 1;
const NO_POS: u32 = u32::MAX;
const NANOS_PER_MINUTE: i64 = 60 * 1_000_000_000;

/// Why a strategy opens nothing new. Never applied to an exit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopCause {
    /// `entries_off = true` in the config.
    OwnerOff,
    /// No daily loss limit was given.
    LimitNotSet,
    /// Today's loss reached the limit. Lasts the day.
    LossLimit,
    /// Its positions do not add up to the order runtime's. Lasts the day.
    BookUnsure,
    /// Today's saved books could not be read. Lasts the day.
    StateUnreadable,
}

impl StopCause {
    const ALL: [Self; 5] = [
        Self::OwnerOff,
        Self::LimitNotSet,
        Self::LossLimit,
        Self::BookUnsure,
        Self::StateUnreadable,
    ];

    /// The reason text on refused orders and in the saved file. O(1).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OwnerOff => "strategy_entries_off",
            Self::LimitNotSet => "strategy_limit_not_set",
            Self::LossLimit => "strategy_loss_limit",
            Self::BookUnsure => "strategy_book_unsure",
            Self::StateUnreadable => "strategy_book_unreadable",
        }
    }

    /// Whether `why` (a Reject row's reason, without its `;key=value` tail) is
    /// a strategy's own stop. The daily report reads it: an entry stopped at
    /// its finish had its fill worked out. O(causes).
    #[must_use]
    pub fn is_stop_reason(why: &str) -> bool {
        why == REASON_NOT_SAVED || Self::ALL.iter().any(|c| c.as_str() == why)
    }

    /// The cause of a saved text; an unknown text reads as an unreadable book.
    fn of_saved(text: &str) -> Self {
        Self::ALL
            .into_iter()
            .find(|c| c.as_str() == text)
            .unwrap_or(Self::StateUnreadable)
    }
}

/// One strategy, as the book needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BookMember {
    pub name: String,
    pub version: u32,
    /// The owner's daily loss limit, rupees. 0 = not decided.
    pub daily_loss_limit_rupees: u32,
    pub entries_off: bool,
}

/// One strategy's day so far, before charges.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Score {
    /// Money made (or lost) by lots already closed, paise.
    pub realised_paise: i64,
    /// The open lots at their last 1 s close, paise.
    pub running_paise: i64,
    pub fills: u64,
    pub entries_refused: u64,
}

impl Score {
    /// Closed plus open, paise. O(1).
    #[must_use]
    pub const fn total_paise(&self) -> i64 {
        self.realised_paise.saturating_add(self.running_paise)
    }
}

/// One order from a strategy, from the moment it is held.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenOrder {
    /// The strategy's slot.
    pub owner: u8,
    /// The contract's index in the day's list.
    pub ki: u32,
    pub key: InstrumentKey,
    pub intent_id: u64,
    pub exit: bool,
    pub side: Side,
    pub asked_lots: u32,
    pub lot_size: u32,
}

#[derive(Debug, Clone, Copy)]
struct Tracked {
    order: OpenOrder,
    /// Handed to the order runtime.
    sent: bool,
    /// Signed shares the chain counted for it, and their average price.
    expected: i64,
    avg_paise: Option<i64>,
}

#[derive(Debug)]
struct Strategy {
    name: String,
    version: u32,
    /// The limit in paise; 0 = none given.
    limit_paise: i64,
    /// From the config; survives the day.
    config_stop: Option<StopCause>,
    /// Fired today.
    day_stop: Option<StopCause>,
    held_entries: u32,
    /// Count of contracts currently open (`shares != 0`) for this strategy. O(1).
    open_contracts: usize,
    score: Score,
}

/// One contract. `owner` is meaningful only while `busy`.
#[derive(Debug, Clone, Copy)]
struct Holding {
    owner: u8,
    /// Shares are held or an order is on the way.
    busy: bool,
    group: u32,
    lot_size: u32,
    open_orders: u32,
    shares: i64,
    /// Cost of the open shares, signed like them, paise.
    cost: i64,
    /// Last 1 s close, paise; 0 = none yet.
    mark: i64,
    running: i64,
}

/// Contracts of one underlying, expiry and call/put.
#[derive(Debug, Clone, Copy)]
struct Group {
    owner: u8,
    busy: u32,
}

/// See the module docs.
#[derive(Debug)]
pub struct StrategyBooks {
    strategies: Vec<Strategy>,
    keys: Vec<InstrumentKey>,
    held: Vec<Holding>,
    groups: Vec<Group>,
    /// Indexes of the busy contracts.
    active: Vec<u32>,
    /// Per contract: index in `active`, or [`NO_POS`], for O(1) `swap_remove`.
    active_pos: Vec<u32>,
    orders: HashMap<i64, Tracked, ahash::RandomState>,
    /// Number of tracked orders currently marked `sent = true`. O(1) `awaits_report`.
    sent_count: usize,
    /// Strategies that ran earlier today and are not loaded now: kept, so a
    /// later start that loads them again still sees their loss and their stop.
    absent: Vec<SavedStrategy>,
    writer: Option<BooksWriter>,
    dirty: bool,
    day: i64,
    minute: i64,
}

impl Holding {
    /// Shares that arrived with no price at all (the order runtime held them
    /// before any price was seen here): their cost is not known yet.
    const fn unpriced(&self) -> bool {
        self.shares != 0 && self.cost == 0 && self.mark == 0
    }

    /// The first price seen becomes the cost of [`Self::unpriced`] shares, so
    /// they never show a profit measured from zero. O(1).
    fn price_unpriced(&mut self, price: i64) {
        if price > 0 && self.unpriced() {
            self.cost = money(self.shares, price);
        }
    }
}

impl StrategyBooks {
    /// Books for `members` (their order is their slot) over the day's
    /// contracts. `label_of` gives a contract's name, from which an option's
    /// underlying, expiry and call/put are read. Cold.
    #[must_use]
    pub fn new<'a>(
        members: &[BookMember],
        universe: &[InstrumentKey],
        label_of: impl Fn(&InstrumentKey) -> Option<&'a str>,
        day: i64,
    ) -> Self {
        let mut ids: HashMap<(u8, &str, &str, &str), u32> = HashMap::new();
        let mut groups = Vec::new();
        let mut held = Vec::with_capacity(universe.len());
        for key in universe {
            let group = match label_of(key)
                .and_then(|label| option_parts(label).or_else(|| future_parts(label)))
            {
                Some((under, expiry, right)) => *ids
                    .entry((key.exchange_segment, under, expiry, right))
                    .or_insert_with(|| {
                        groups.push(Group {
                            owner: NO_OWNER,
                            busy: 0,
                        });
                        u32::try_from(groups.len() - 1).unwrap_or(UNKNOWN_GROUP)
                    }),
                None if is_derivative(key.exchange_segment) => UNKNOWN_GROUP,
                None => NO_GROUP,
            };
            held.push(Holding {
                owner: NO_OWNER,
                busy: false,
                group,
                lot_size: 0,
                open_orders: 0,
                shares: 0,
                cost: 0,
                mark: 0,
                running: 0,
            });
        }
        let strategies = members
            .iter()
            .map(|m| Strategy {
                name: m.name.clone(),
                version: m.version,
                limit_paise: i64::from(m.daily_loss_limit_rupees) * 100,
                config_stop: if m.entries_off {
                    Some(StopCause::OwnerOff)
                } else if m.daily_loss_limit_rupees == 0 {
                    Some(StopCause::LimitNotSet)
                } else {
                    None
                },
                day_stop: None,
                held_entries: 0,
                open_contracts: 0,
                score: Score::default(),
            })
            .collect();
        let active_pos = vec![NO_POS; universe.len()];
        Self {
            strategies,
            keys: universe.to_vec(),
            held,
            groups,
            active: Vec::with_capacity(MAX_PENDING_ORDERS),
            active_pos,
            orders: HashMap::with_capacity_and_hasher(
                MAX_PENDING_ORDERS * 2,
                ahash::RandomState::new(),
            ),
            sent_count: 0,
            absent: Vec::new(),
            writer: None,
            dirty: true,
            day,
            minute: i64::MIN,
        }
    }

    /// Saves the books through `writer` from now on. O(1).
    #[must_use]
    pub fn with_writer(mut self, writer: BooksWriter) -> Self {
        self.writer = Some(writer);
        self
    }

    /// Puts back what a run earlier today saved: who holds what, each score,
    /// each stop that fired. A position of a strategy that is not loaded now
    /// is kept with no owner, so anyone may close it and nobody may add to
    /// it; its score and stop stay in the file, and should it be loaded again
    /// today it opens nothing. A position in a contract not in today's list
    /// cannot be followed: it is logged, and its strategy opens nothing more
    /// today. The limits are judged once, on the whole restored score (and on
    /// the limit configured now). O(saved).
    pub fn restore(&mut self, saved: &SavedBooks) {
        for s in &saved.strategies {
            let Some(mine) = self.strategies.iter_mut().find(|m| m.name == s.name) else {
                self.absent.push(s.clone());
                continue;
            };
            mine.score.realised_paise = s.realised_paise;
            mine.score.fills = s.fills;
            mine.score.entries_refused = s.entries_refused;
            mine.day_stop = s.stop.as_deref().map(StopCause::of_saved);
        }
        let index: HashMap<InstrumentKey, usize> =
            self.keys.iter().enumerate().map(|(i, k)| (*k, i)).collect();
        for h in &saved.holdings {
            let owner = h
                .owner
                .as_ref()
                .and_then(|n| self.strategies.iter().position(|m| m.name == *n))
                .and_then(|i| u8::try_from(i).ok())
                .unwrap_or(NO_OWNER);
            // A position loses its owner's name below, so a strategy that is
            // not loaded now could not be told about it later.
            if let Some(gone) = self
                .absent
                .iter_mut()
                .find(|a| h.owner.as_ref() == Some(&a.name))
                && gone.stop.is_none()
            {
                gone.stop = Some(StopCause::BookUnsure.as_str().to_owned());
            }
            let key = InstrumentKey {
                security_id: h.security_id,
                exchange_segment: h.segment,
            };
            let Some(&k) = index.get(&key) else {
                warn!(
                    code = ErrorCode::OrderReady01GateRefused.code_str(),
                    source = "strategy_books_position_outside_list",
                    security_id = h.security_id,
                    segment = h.segment,
                    shares = h.shares,
                    "strategy books: a paper position saved earlier today is in a contract \
                     that is not in today's list, so it can be neither priced nor closed here"
                );
                self.stop(owner, StopCause::BookUnsure);
                continue;
            };
            let Some(mine) = self.held.get_mut(k) else {
                continue;
            };
            let (old_owner, was_open) = (mine.owner, mine.shares != 0);
            mine.owner = owner;
            mine.shares = h.shares;
            mine.cost = h.cost_paise;
            mine.lot_size = h.lot_size;
            mine.mark = h.mark_paise.max(0);
            self.update_open_contracts(old_owner, was_open, owner, h.shares != 0);
            // Not judged yet: half of the positions is not the score.
            self.revalue(k);
            self.refresh_busy(k);
        }
        // An unreadable book stopped everybody; a strategy it could not name
        // is not free of it.
        if saved
            .strategies
            .iter()
            .any(|s| s.stop.as_deref() == Some(StopCause::StateUnreadable.as_str()))
        {
            self.stop_all(StopCause::StateUnreadable);
        }
        for i in 0..self.strategies.len() {
            self.check_limit(slot_of(i));
        }
        self.dirty = true;
    }

    /// Stops new entries from every strategy for the day. O(strategies).
    pub fn stop_all(&mut self, cause: StopCause) {
        for i in 0..self.strategies.len() {
            self.stop(slot_of(i), cause);
        }
    }

    /// A new day: nothing held, every score at zero, only the config's stops
    /// left. Cold.
    pub fn start_day(&mut self, day: i64) {
        self.day = day;
        self.orders.clear();
        self.sent_count = 0;
        self.active.clear();
        self.active_pos.fill(NO_POS);
        self.absent.clear();
        for g in &mut self.groups {
            g.owner = NO_OWNER;
            g.busy = 0;
        }
        for h in &mut self.held {
            *h = Holding {
                owner: NO_OWNER,
                busy: false,
                group: h.group,
                lot_size: 0,
                open_orders: 0,
                shares: 0,
                cost: 0,
                mark: 0,
                running: 0,
            };
        }
        for s in &mut self.strategies {
            s.day_stop = None;
            s.held_entries = 0;
            s.open_contracts = 0;
            s.score = Score::default();
        }
        self.dirty = true;
    }

    /// The name and version of the recipe in slot `owner`. O(1).
    #[must_use]
    pub fn recipe_of(&self, owner: u8) -> Option<(&str, u32)> {
        self.strategies
            .get(usize::from(owner))
            .map(|s| (s.name.as_str(), s.version))
    }

    /// The score of slot `owner`. O(1).
    #[must_use]
    pub fn score(&self, owner: u8) -> Score {
        self.strategies
            .get(usize::from(owner))
            .map_or_else(Score::default, |s| s.score)
    }

    /// Why slot `owner` opens nothing new, if it may not. O(1), one load.
    #[must_use]
    pub fn entry_stop(&self, owner: u8) -> Option<&'static str> {
        let Some(s) = self.strategies.get(usize::from(owner)) else {
            return Some(REASON_NOT_IN_BOOK);
        };
        if let Some(c) = s.day_stop.or(s.config_stop) {
            return Some(c.as_str());
        }
        self.writer
            .as_ref()
            .is_some_and(BooksWriter::failing)
            .then_some(REASON_NOT_SAVED)
    }

    /// [`Self::entry_stop`] for an entry already held, by its signal. An exit
    /// is never stopped. O(1).
    #[must_use]
    pub fn held_entry_stop(&self, signal_id: i64) -> Option<&'static str> {
        let t = self.orders.get(&signal_id)?;
        if t.order.exit {
            return None;
        }
        self.entry_stop(t.order.owner)
    }

    /// Whether slot `owner` may open contract `ki` now. O(1).
    ///
    /// # Errors
    /// The refusal reason.
    pub fn judge_entry(&self, owner: u8, ki: u32) -> Result<(), &'static str> {
        if let Some(why) = self.entry_stop(owner) {
            return Err(why);
        }
        let (Some(s), Some(h)) = (
            self.strategies.get(usize::from(owner)),
            self.held.get(ki as usize),
        ) else {
            return Err(REASON_NOT_IN_BOOK);
        };
        if h.busy && h.owner != owner {
            return Err(if h.owner == NO_OWNER {
                REASON_HELD_UNKNOWN
            } else {
                REASON_HELD_BY_OTHER
            });
        }
        if self.strategies.len() > 1 {
            if h.group == UNKNOWN_GROUP {
                return Err(REASON_FACTS_UNKNOWN);
            }
            if self
                .groups
                .get(h.group as usize)
                .is_some_and(|g| g.busy > 0 && g.owner != owner)
            {
                return Err(REASON_SAME_SIDE_HELD);
            }
        }
        if s.held_entries >= MAX_HELD_ENTRIES {
            return Err(REASON_ENTRY_QUOTA);
        }
        Ok(())
    }

    /// Whether slot `owner` may close contract `ki`: only another strategy's
    /// position is refused. O(1).
    ///
    /// # Errors
    /// The refusal reason.
    pub fn judge_exit(&self, owner: u8, ki: u32) -> Result<(), &'static str> {
        match self.held.get(ki as usize) {
            Some(h) if h.busy && h.owner != NO_OWNER && h.owner != owner => {
                Err(REASON_EXIT_OF_OTHER)
            }
            _ => Ok(()),
        }
    }

    /// An intent refused before any order was held: its answer. O(1).
    pub fn on_refused(
        &mut self,
        owner: u8,
        intent: &OrderIntent,
        ki: Option<u32>,
        now_ns: i64,
    ) -> OrderNotice {
        let exit = intent.kind == IntentKind::Exit;
        if !exit && let Some(s) = self.strategies.get_mut(usize::from(owner)) {
            s.score.entries_refused = s.score.entries_refused.saturating_add(1);
        }
        OrderNotice {
            strategy: owner,
            intent_id: intent.intent_id,
            key: intent.key,
            exit,
            side: intent.side,
            outcome: OrderOutcome::Refused,
            asked_lots: intent.qty_lots,
            filled_lots: 0,
            avg_price_paise: None,
            net_lots: ki.map_or(0, |ki| self.net_lots(owner, ki)),
            at_ist_ns: now_ns,
        }
    }

    /// An order is held while its fill is worked out. O(1).
    pub fn on_held(&mut self, signal_id: i64, order: OpenOrder) {
        let k = order.ki as usize;
        let Some(h) = self.held.get_mut(k) else {
            return;
        };
        if !h.busy {
            h.owner = order.owner;
        }
        h.lot_size = order.lot_size;
        h.open_orders = h.open_orders.saturating_add(1);
        if !order.exit
            && let Some(s) = self.strategies.get_mut(usize::from(order.owner))
        {
            s.held_entries = s.held_entries.saturating_add(1);
        }
        if let Some(old) = self.orders.insert(
            signal_id,
            Tracked {
                order,
                sent: false,
                expected: 0,
                avg_paise: None,
            },
        ) && old.sent
        {
            self.sent_count = self.sent_count.saturating_sub(1);
        }
        self.refresh_busy(k);
    }

    /// The order went to the order runtime with `expected` signed shares
    /// filled at `avg_paise`. O(1).
    pub fn on_sent(&mut self, signal_id: i64, expected: i64, avg_paise: Option<i64>) {
        let Some(t) = self.orders.get_mut(&signal_id) else {
            return;
        };
        t.expected = expected;
        t.avg_paise = avg_paise;
        if !std::mem::replace(&mut t.sent, true) {
            self.sent_count = self.sent_count.saturating_add(1);
            let order = t.order;
            self.leave_held(&order);
        }
    }

    /// The order runtime booked `signal_id` at `avg_paise`, which is not the
    /// price it was sent with when an exit went out late. Called just before
    /// that order's [`Self::on_report`]. O(1).
    pub fn on_booked_price(&mut self, signal_id: i64, avg_paise: i64) {
        if let Some(t) = self.orders.get_mut(&signal_id) {
            t.avg_paise = Some(avg_paise);
        }
    }

    /// The order ended and the order runtime will never book it: its answer,
    /// once. O(1).
    pub fn on_ended(&mut self, signal_id: i64, now_ns: i64) -> Option<OrderNotice> {
        let t = self.orders.remove(&signal_id)?;
        if t.sent {
            self.sent_count = self.sent_count.saturating_sub(1);
        } else {
            self.leave_held(&t.order);
        }
        self.close_order(&t.order);
        if !t.order.exit
            && let Some(s) = self.strategies.get_mut(usize::from(t.order.owner))
        {
            s.score.entries_refused = s.score.entries_refused.saturating_add(1);
        }
        Some(self.notice(&t, OrderOutcome::Refused, 0, now_ns))
    }

    /// The order runtime holds `net` signed shares of contract `ki`, having
    /// booked (or refused) the order `signal_id`. `None` for a report about no
    /// order (a restart's opening position). O(1).
    ///
    /// What was booked is the change since the last report, so it is the
    /// runtime's own figure. A change the order cannot explain leaves the book
    /// at the runtime's count, priced at the last close, and stops new entries
    /// of the contract's owner for the day (of every strategy when shares
    /// appear that nobody owns).
    pub fn on_report(
        &mut self,
        signal_id: Option<i64>,
        ki: u32,
        net: i64,
        now_ns: i64,
    ) -> Option<OrderNotice> {
        let k = ki as usize;
        let change = net.saturating_sub(self.held.get(k)?.shares);
        let t = signal_id.and_then(|s| self.orders.remove(&s));
        let mut booked = 0;
        if let Some(t) = &t {
            if t.sent {
                self.sent_count = self.sent_count.saturating_sub(1);
            } else {
                self.leave_held(&t.order);
            }
            booked = change.clamp(t.expected.min(0), t.expected.max(0));
            if booked != 0 {
                self.book(k, booked, t.avg_paise);
                if let Some(s) = self.strategies.get_mut(usize::from(t.order.owner)) {
                    s.score.fills = s.score.fills.saturating_add(1);
                }
            }
        }
        let rest = change.saturating_sub(booked);
        if rest != 0 {
            self.unexplained(k, rest);
        }
        self.dirty |= change != 0;
        let notice = t.map(|t| {
            self.close_order(&t.order);
            let lots = lots_of(booked, t.order.lot_size);
            let outcome = if booked == 0 && t.expected != 0 {
                OrderOutcome::Refused
            } else if booked == 0 {
                OrderOutcome::NotFilled
            } else if lots < u64::from(t.order.asked_lots) {
                OrderOutcome::PartFilled
            } else {
                OrderOutcome::Filled
            };
            self.notice(&t, outcome, lots, now_ns)
        });
        self.refresh_busy(k);
        if let Some(n) = notice
            && n.outcome == OrderOutcome::Refused
            && !n.exit
            && let Some(s) = self.strategies.get_mut(usize::from(n.strategy))
        {
            s.score.entries_refused = s.score.entries_refused.saturating_add(1);
        }
        notice
    }

    /// The order runtime held `net` signed shares of contract `ki` just before
    /// it worked on the order it reports next. Any difference from this book
    /// (the runtime lost a position in a restart, or a report was lost) is
    /// settled first, as [`Self::on_report`] settles an unexplained change, so
    /// it is never told to a strategy as its own fill. O(1).
    pub fn on_count(&mut self, ki: u32, net: i64, now_ns: i64) {
        let _no_order = self.on_report(None, ki, net, now_ns);
    }

    /// A 1 s close of contract `ki`. O(1).
    pub fn on_mark(&mut self, ki: u32, price_paise: i64) {
        let k = ki as usize;
        let Some(h) = self.held.get_mut(k) else {
            return;
        };
        if price_paise <= 0 {
            return;
        }
        h.price_unpriced(price_paise);
        h.mark = price_paise;
        if h.shares != 0 {
            self.remark(k);
        }
    }

    /// Whether an order handed to the order runtime has no answer yet. O(1).
    pub(super) fn awaits_report(&self) -> bool {
        self.sent_count > 0
    }

    /// The positions held: contract index and signed shares. O(held).
    pub fn positions(&self) -> impl Iterator<Item = (u32, i64)> + '_ {
        self.active
            .iter()
            .filter_map(|&ki| Some((ki, self.held.get(ki as usize)?.shares)))
            .filter(|(_, shares)| *shares != 0)
    }

    /// The end of one pass of the chain: hands changed books to the writer,
    /// and logs one line per active strategy when the minute turns. Two
    /// compares when neither is due; O(strategies) on minute turn.
    pub fn end_of_pass(&mut self, now_ns: i64) {
        if self.dirty {
            self.dirty = false;
            if let Some(w) = &self.writer {
                w.publish(self.saved());
            }
        }
        let minute = now_ns.div_euclid(NANOS_PER_MINUTE);
        if minute == self.minute {
            return;
        }
        self.minute = minute;
        for (i, s) in self.strategies.iter().enumerate() {
            if s.score == Score::default() && s.held_entries == 0 && s.open_contracts == 0 {
                continue;
            }
            let owner = slot_of(i);
            info!(
                strategy = %s.name,
                version = s.version,
                realised_paise = s.score.realised_paise,
                running_paise = s.score.running_paise,
                open_contracts = s.open_contracts,
                fills = s.score.fills,
                entries_refused = s.score.entries_refused,
                new_entries = self.entry_stop(owner).unwrap_or("on"),
                "strategy book (paper, before charges)"
            );
        }
    }

    /// Everything a restart needs. O(positions held).
    #[must_use]
    pub fn saved(&self) -> SavedBooks {
        SavedBooks {
            day: self.day,
            strategies: self
                .strategies
                .iter()
                .map(|s| SavedStrategy {
                    name: s.name.clone(),
                    version: s.version,
                    realised_paise: s.score.realised_paise,
                    fills: s.score.fills,
                    entries_refused: s.score.entries_refused,
                    stop: s.day_stop.map(|c| c.as_str().to_owned()),
                })
                .chain(self.absent.iter().cloned())
                .collect(),
            holdings: self
                .active
                .iter()
                .filter_map(|&ki| {
                    let k = ki as usize;
                    let (h, key) = (self.held.get(k)?, self.keys.get(k)?);
                    (h.shares != 0).then(|| SavedHolding {
                        security_id: key.security_id,
                        segment: key.exchange_segment,
                        owner: self.recipe_of(h.owner).map(|(n, _)| n.to_owned()),
                        shares: h.shares,
                        cost_paise: h.cost,
                        lot_size: h.lot_size,
                        mark_paise: h.mark,
                    })
                })
                .collect(),
        }
    }

    /// Signed lots slot `owner` holds in contract `ki`. O(1).
    fn net_lots(&self, owner: u8, ki: u32) -> i64 {
        self.held
            .get(ki as usize)
            .filter(|h| h.busy && h.owner == owner && h.lot_size > 0)
            .map_or(0, |h| h.shares / i64::from(h.lot_size))
    }

    fn notice(
        &self,
        t: &Tracked,
        outcome: OrderOutcome,
        filled_lots: u64,
        now_ns: i64,
    ) -> OrderNotice {
        let o = &t.order;
        OrderNotice {
            strategy: o.owner,
            intent_id: o.intent_id,
            key: o.key,
            exit: o.exit,
            side: o.side,
            outcome,
            asked_lots: o.asked_lots,
            filled_lots: u32::try_from(filled_lots).unwrap_or(u32::MAX),
            avg_price_paise: if filled_lots > 0 { t.avg_paise } else { None },
            net_lots: self.net_lots(o.owner, o.ki),
            at_ist_ns: now_ns,
        }
    }

    /// `order` no longer waits for its fill. O(1).
    fn leave_held(&mut self, order: &OpenOrder) {
        if !order.exit
            && let Some(s) = self.strategies.get_mut(usize::from(order.owner))
        {
            s.held_entries = s.held_entries.saturating_sub(1);
        }
    }

    /// `order` is over: one order less on its contract.
    fn close_order(&mut self, order: &OpenOrder) {
        let k = order.ki as usize;
        if let Some(h) = self.held.get_mut(k) {
            h.open_orders = h.open_orders.saturating_sub(1);
        }
        self.refresh_busy(k);
    }

    /// Maintains each strategy's O(1) `open_contracts` count when a holding
    /// transitions between flat and open or changes owner. O(1).
    fn update_open_contracts(
        &mut self,
        old_owner: u8,
        was_open: bool,
        new_owner: u8,
        now_open: bool,
    ) {
        if was_open == now_open && old_owner == new_owner {
            return;
        }
        if was_open && let Some(s) = self.strategies.get_mut(usize::from(old_owner)) {
            s.open_contracts = s.open_contracts.saturating_sub(1);
        }
        if now_open && let Some(s) = self.strategies.get_mut(usize::from(new_owner)) {
            s.open_contracts = s.open_contracts.saturating_add(1);
        }
    }

    /// Books `q` signed shares of contract `k` at `price`. A booked fill with
    /// no usable price makes the owner's score unsure. O(1).
    fn book(&mut self, k: usize, q: i64, price: Option<i64>) {
        let Some(h) = self.held.get_mut(k) else {
            return;
        };
        let owner = h.owner;
        let was_open = h.shares != 0;
        let known = price.filter(|p| *p > 0);
        if let Some(p) = known {
            h.price_unpriced(p);
        }
        // The last close, else the average paid: neither invents a profit
        // that no price ever showed. With neither the shares stay unpriced
        // until the first price.
        let price = known.unwrap_or_else(|| {
            if h.mark > 0 || h.shares == 0 {
                h.mark
            } else {
                h.cost.checked_div(h.shares).unwrap_or(0)
            }
        });
        let (shares, cost, made) = apply_fill((h.shares, h.cost), q, price);
        h.shares = shares;
        h.cost = cost;
        if h.mark == 0 {
            h.mark = price;
        }
        let now_open = shares != 0;
        self.update_open_contracts(owner, was_open, owner, now_open);
        if let Some(s) = self.strategies.get_mut(usize::from(owner)) {
            s.score.realised_paise = s.score.realised_paise.saturating_add(made);
        }
        if known.is_none() {
            self.stop(owner, StopCause::BookUnsure);
        }
        self.remark(k);
        self.check_limit(owner);
    }

    /// The runtime's count of contract `k` moved by `rest` shares no order of
    /// ours explains. New shares that nobody owns are on no strategy's score,
    /// so every strategy stops. O(1), O(strategies) then.
    fn unexplained(&mut self, k: usize, rest: i64) {
        let (owner, before) = self
            .held
            .get(k)
            .map_or((NO_OWNER, 0), |h| (h.owner, h.shares));
        warn!(
            code = ErrorCode::OrderReady01GateRefused.code_str(),
            source = "strategy_books_unexplained_change",
            security_id = self.keys.get(k).map_or(0, |key| key.security_id),
            shares = rest,
            strategy = self.recipe_of(owner).map_or("unknown", |(n, _)| n),
            "strategy books: the paper order book changed a position by shares no \
             strategy's order explains; the owner (every strategy when shares appear \
             that nobody owns) opens nothing more today, and closing still works"
        );
        self.book(k, rest, None);
        // Fewer of shares already known to be nobody's (a part close) is no news.
        if owner == NO_OWNER
            && self.held.get(k).is_some_and(|h| {
                h.shares != 0
                    && (h.shares.unsigned_abs() > before.unsigned_abs()
                        || (h.shares > 0) != (before > 0))
            })
        {
            self.stop_all(StopCause::BookUnsure);
        }
    }

    /// [`Self::revalue`], then the owner's limit. O(1).
    fn remark(&mut self, k: usize) {
        if let Some(owner) = self.revalue(k) {
            self.check_limit(owner);
        }
    }

    /// Recomputes contract `k`'s open profit into its owner's score; the owner
    /// when its score moved. O(1).
    fn revalue(&mut self, k: usize) -> Option<u8> {
        let h = self.held.get_mut(k)?;
        let now = if h.shares == 0 || h.mark <= 0 || h.owner == NO_OWNER {
            0
        } else {
            money(h.shares, h.mark).saturating_sub(h.cost)
        };
        let change = now.saturating_sub(h.running);
        h.running = now;
        let owner = h.owner;
        if change == 0 {
            return None;
        }
        let s = self.strategies.get_mut(usize::from(owner))?;
        s.score.running_paise = s.score.running_paise.saturating_add(change);
        Some(owner)
    }

    /// Stops slot `owner` when its loss reached its limit. O(1).
    fn check_limit(&mut self, owner: u8) {
        if self.strategies.get(usize::from(owner)).is_some_and(|s| {
            s.limit_paise > 0 && s.score.total_paise() <= s.limit_paise.saturating_neg()
        }) {
            self.stop(owner, StopCause::LossLimit);
        }
    }

    /// Stops new entries of slot `owner` for the day. The first cause stays;
    /// one log line per strategy and day. O(1).
    fn stop(&mut self, owner: u8, cause: StopCause) {
        let Some(s) = self.strategies.get_mut(usize::from(owner)) else {
            return;
        };
        if s.day_stop.is_some() {
            return;
        }
        s.day_stop = Some(cause);
        self.dirty = true;
        warn!(
            code = ErrorCode::OrderReady01GateRefused.code_str(),
            source = "strategy_entries_stopped",
            strategy = %s.name,
            cause = cause.as_str(),
            total_paise = s.score.total_paise(),
            limit_paise = s.limit_paise,
            "strategy books: this paper strategy opens nothing more today; its open \
             trades can still be closed, and the other strategies go on"
        );
    }

    /// Moves contract `k` in or out of the held set after a change. O(1) on
    /// the common paths; O(active) on the `NO_OWNER` recovery branch when a
    /// mixed-owner group loses a member and re-checks remaining active slots.
    fn refresh_busy(&mut self, k: usize) {
        let Some(h) = self.held.get_mut(k) else {
            return;
        };
        let busy = h.shares != 0 || h.open_orders > 0;
        if busy == h.busy {
            return;
        }
        h.busy = busy;
        let (owner, group_id) = (h.owner, h.group);
        let ki = u32::try_from(k).unwrap_or(u32::MAX);
        if busy {
            if let Some(slot) = self.active_pos.get_mut(k)
                && *slot == NO_POS
            {
                *slot = u32::try_from(self.active.len()).unwrap_or(NO_POS);
                self.active.push(ki);
            }
            if let Some(g) = self.groups.get_mut(group_id as usize) {
                if g.busy == 0 {
                    g.owner = owner;
                } else if g.owner != owner {
                    g.owner = NO_OWNER;
                }
                g.busy = g.busy.saturating_add(1);
            }
        } else {
            h.owner = NO_OWNER;
            h.cost = 0;
            if let Some(pos) = self.active_pos.get(k).copied().filter(|&p| p != NO_POS) {
                let idx = pos as usize;
                self.active_pos[k] = NO_POS;
                if idx < self.active.len() {
                    self.active.swap_remove(idx);
                    if let Some(&moved_ki) = self.active.get(idx)
                        && let Some(moved_slot) = self.active_pos.get_mut(moved_ki as usize)
                    {
                        *moved_slot = pos;
                    }
                }
            }
            if let Some(g) = self.groups.get_mut(group_id as usize) {
                g.busy = g.busy.saturating_sub(1);
                if g.busy == 0 {
                    g.owner = NO_OWNER;
                } else if g.owner == NO_OWNER {
                    let mut sole: Option<u8> = None;
                    let mut mixed = false;
                    for &active_ki in &self.active {
                        if let Some(ah) = self.held.get(active_ki as usize)
                            && ah.group == group_id
                        {
                            if ah.owner == NO_OWNER {
                                mixed = true;
                                break;
                            }
                            match sole {
                                None => sole = Some(ah.owner),
                                Some(prev) if prev != ah.owner => {
                                    mixed = true;
                                    break;
                                }
                                Some(_) => {}
                            }
                        }
                    }
                    if !mixed && let Some(recovered) = sole {
                        g.owner = recovered;
                    }
                }
            }
        }
    }
}

/// `q` signed shares at `price` onto `(shares, cost)`: the new pair and the
/// money the closed part made. Average cost; closing the last share takes the
/// whole cost out, so nothing is lost to rounding. O(1).
fn apply_fill((shares, cost): (i64, i64), q: i64, price: i64) -> (i64, i64, i64) {
    if shares == 0 || q == 0 || (shares > 0) == (q > 0) {
        return (
            shares.saturating_add(q),
            cost.saturating_add(money(q, price)),
            0,
        );
    }
    let all = shares.unsigned_abs() <= q.unsigned_abs();
    // Signed like `shares`.
    let closed = if all { shares } else { q.saturating_neg() };
    let closed_cost = if all {
        cost
    } else {
        narrow(i128::from(cost) * i128::from(closed) / i128::from(shares))
    };
    let made = money(closed, price).saturating_sub(closed_cost);
    let turned = q.saturating_add(closed);
    if all {
        (turned, money(turned, price), made)
    } else {
        (
            shares.saturating_sub(closed),
            cost.saturating_sub(closed_cost),
            made,
        )
    }
}

fn money(shares: i64, price: i64) -> i64 {
    narrow(i128::from(shares) * i128::from(price))
}

fn narrow(v: i128) -> i64 {
    i64::try_from(v).unwrap_or(if v < 0 { i64::MIN } else { i64::MAX })
}

fn lots_of(shares: i64, lot_size: u32) -> u64 {
    shares.unsigned_abs() / u64::from(lot_size.max(1))
}

fn slot_of(i: usize) -> u8 {
    u8::try_from(i).unwrap_or(NO_OWNER)
}

pub(super) fn is_derivative(segment: u8) -> bool {
    matches!(
        ExchangeSegment::from_byte(segment),
        Some(ExchangeSegment::NseFno | ExchangeSegment::BseFno)
    )
}

/// The underlying, expiry and call/put of an option's label, such as
/// `HAVELLS-23Nov2026-1260-CE` or `BAJAJ-AUTO-24Nov2026-9000-PE`. `None` when
/// it is not one. O(label).
fn option_parts(label: &str) -> Option<(&str, &str, &str)> {
    let (rest, right) = label.rsplit_once('-')?;
    let (rest, strike) = rest.rsplit_once('-')?;
    let (under, expiry) = rest.rsplit_once('-')?;
    let ok = matches!(right, "CE" | "PE")
        && strike
            .parse::<f64>()
            .is_ok_and(|s| s.is_finite() && s > 0.0)
        && !under.is_empty()
        && expiry.bytes().any(|b| b.is_ascii_digit())
        && expiry.bytes().any(|b| b.is_ascii_alphabetic());
    ok.then_some((under, expiry, right))
}

/// The underlying, expiry and `"FUT"` marker of a futures label, such as
/// `NIFTY-Jun2026-FUT`, `BANKNIFTY-25Jun2026-FUT`, or
/// `BAJAJ-AUTO-Jun2026-FUT`. `None` when it is not one. O(label).
fn future_parts(label: &str) -> Option<(&str, &str, &str)> {
    let (rest, right) = label.rsplit_once('-')?;
    let (under, expiry) = rest.rsplit_once('-')?;
    let ok = right == "FUT"
        && !under.is_empty()
        && expiry.bytes().any(|b| b.is_ascii_digit())
        && expiry.bytes().any(|b| b.is_ascii_alphabetic());
    ok.then_some((under, expiry, right))
}

#[cfg(test)]
#[path = "strategy_books_tests.rs"]
mod tests;

#[cfg(test)]
mod wave42_tests {
    use super::*;

    fn member(name: &str, version: u32) -> BookMember {
        BookMember {
            name: name.to_owned(),
            version,
            daily_loss_limit_rupees: 10_000,
            entries_off: false,
        }
    }

    #[test]
    fn test_wave42_strategy_books_futures_grouping_and_invalid_labels() {
        assert_eq!(
            future_parts("NIFTY-Jun2026-FUT"),
            Some(("NIFTY", "Jun2026", "FUT"))
        );
        assert_eq!(
            future_parts("BAJAJ-AUTO-25Jun2026-FUT"),
            Some(("BAJAJ-AUTO", "25Jun2026", "FUT"))
        );
        for bad in [
            "",
            "-",
            "NIFTY-FUT",
            "-Jun2026-FUT",
            "NIFTY-2026-FUT",
            "NIFTY-Jun-FUT",
            "NIFTY-Jun2026-CE",
            "NIFTY-25Jun2026-26000-CE",
            "weird",
        ] {
            assert_eq!(future_parts(bad), None, "{bad}");
        }

        let nse_fut = InstrumentKey {
            security_id: 50_001,
            exchange_segment: ExchangeSegment::NseFno.binary_code(),
        };
        let bse_fut = InstrumentKey {
            security_id: 50_002,
            exchange_segment: ExchangeSegment::BseFno.binary_code(),
        };
        let nse_ce = InstrumentKey {
            security_id: 50_003,
            exchange_segment: ExchangeSegment::NseFno.binary_code(),
        };
        let bad_deriv = InstrumentKey {
            security_id: 50_004,
            exchange_segment: ExchangeSegment::NseFno.binary_code(),
        };
        let universe = [nse_fut, bse_fut, nse_ce, bad_deriv];
        let books = StrategyBooks::new(
            &[member("alpha", 1), member("beta", 1)],
            &universe,
            |k| match k.security_id {
                50_001 => Some("NIFTY-25Jun2026-FUT"),
                50_002 => Some("SENSEX-Jun2026-FUT"),
                50_003 => Some("NIFTY-25Jun2026-25000-CE"),
                50_004 => Some("NIFTY-FUT"),
                _ => None,
            },
            20_500,
        );
        assert_ne!(books.held[0].group, UNKNOWN_GROUP);
        assert_ne!(books.held[1].group, UNKNOWN_GROUP);
        assert_ne!(books.held[0].group, books.held[2].group);
        assert_eq!(books.held[3].group, UNKNOWN_GROUP);
        assert_eq!(books.judge_entry(0, 0), Ok(()));
        assert_eq!(books.judge_entry(1, 1), Ok(()));
        assert_eq!(books.judge_entry(0, 3), Err(REASON_FACTS_UNKNOWN));
    }

    #[test]
    fn test_wave42_strategy_books_mixed_owner_and_o1_bookkeeping() {
        let ce1 = InstrumentKey {
            security_id: 60_001,
            exchange_segment: ExchangeSegment::NseFno.binary_code(),
        };
        let ce2 = InstrumentKey {
            security_id: 60_002,
            exchange_segment: ExchangeSegment::NseFno.binary_code(),
        };
        let ce3 = InstrumentKey {
            security_id: 60_003,
            exchange_segment: ExchangeSegment::NseFno.binary_code(),
        };
        let universe = [ce1, ce2, ce3];
        let mut books = StrategyBooks::new(
            &[member("alpha", 1), member("beta", 1)],
            &universe,
            |k| match k.security_id {
                60_001 => Some("NIFTY-25Jun2026-25000-CE"),
                60_002 => Some("NIFTY-25Jun2026-25050-CE"),
                60_003 => Some("NIFTY-25Jun2026-25100-CE"),
                _ => None,
            },
            20_500,
        );

        // Restoring two holdings in the SAME option group with DIFFERENT owners
        // must mark the group `NO_OWNER` so neither strategy can enter a third strike
        // in that mixed-owner group until both positions clear.
        books.restore(&SavedBooks {
            day: 20_500,
            strategies: vec![],
            holdings: vec![
                SavedHolding {
                    security_id: ce1.security_id,
                    segment: ce1.exchange_segment,
                    owner: Some("alpha".to_owned()),
                    shares: 65,
                    cost_paise: 65 * 10_000,
                    lot_size: 65,
                    mark_paise: 10_000,
                },
                SavedHolding {
                    security_id: ce2.security_id,
                    segment: ce2.exchange_segment,
                    owner: Some("beta".to_owned()),
                    shares: 65,
                    cost_paise: 65 * 10_000,
                    lot_size: 65,
                    mark_paise: 10_000,
                },
            ],
        });
        assert_eq!(books.strategies[0].open_contracts, 1);
        assert_eq!(books.strategies[1].open_contracts, 1);
        assert_eq!(books.judge_entry(0, 2), Err(REASON_SAME_SIDE_HELD));
        assert_eq!(books.judge_entry(1, 2), Err(REASON_SAME_SIDE_HELD));

        // O(1) sent_count + active_pos swap_remove on close of first active entry.
        assert!(!books.awaits_report());
        books.on_held(
            101,
            OpenOrder {
                owner: 0,
                ki: 0,
                key: ce1,
                intent_id: 1,
                exit: true,
                side: Side::Sell,
                asked_lots: 1,
                lot_size: 65,
            },
        );
        assert!(!books.awaits_report());
        books.on_sent(101, -65, Some(10_500));
        assert!(books.awaits_report());
        books.on_report(Some(101), 0, 0, 1_000);
        assert!(!books.awaits_report());
        assert_eq!(books.strategies[0].open_contracts, 0);
        assert_eq!(books.strategies[1].open_contracts, 1);
        assert_eq!(books.active_pos[0], NO_POS);
        assert_eq!(books.active_pos[1], 0, "swap_remove updated moved index");
        assert_eq!(books.active, vec![1]);

        // Closing beta's position empties the group and re-opens it.
        books.on_held(
            102,
            OpenOrder {
                owner: 1,
                ki: 1,
                key: ce2,
                intent_id: 2,
                exit: true,
                side: Side::Sell,
                asked_lots: 1,
                lot_size: 65,
            },
        );
        books.on_sent(102, -65, Some(10_500));
        books.on_report(Some(102), 1, 0, 2_000);
        assert_eq!(books.strategies[1].open_contracts, 0);
        assert!(books.active.is_empty());
        assert_eq!(books.active_pos[1], NO_POS);
        assert_eq!(books.judge_entry(0, 2), Ok(()));
    }
}
