//! Several approved strategies on one paper chain.
//!
//! One thread, one tick feed and one candle book, as before; behind them, up
//! to [`MAX_STRATEGIES`] engines instead of one. [`StrategyDesk`] is itself a
//! [`StrategyEngine`], so the chain does not know how many it runs:
//!
//! * each strategy sees only its own contracts and its own candle sizes, with
//!   its own intent list, so a busy one cannot crowd out the others;
//! * at one candle, exits go out before entries, and among equals the
//!   strategy listed first in `[strategy_books]` goes first;
//! * a strategy whose setup or configuration is refused is left out, by name,
//!   and the others run;
//! * each answer to an order goes to the strategy that asked.
//!
//! Limits: the engines share the chain's thread, so one that is slow slows
//! the others, and one that panics ends the process (contract R6 and R7). The
//! exits-first order holds within one candle of one contract, not across the
//! contracts whose candles end at the same second.
//!
//! PAPER ONLY, and never built unless `[strategy_books] enabled` is set.
//!
//! # Cost
//!
//! Per tick: one hash probe, plus one engine call for each strategy that
//! trades the contract (at most [`MAX_STRATEGIES`]); no allocation. The cost
//! grows with every strategy: measure before raising the limit.

use std::collections::HashMap;
use std::path::Path;

use tickvault_common::config::LiveFillConfig;
use tickvault_common::error_code::ErrorCode;
use tickvault_common::strategy_books_config::{MAX_STRATEGIES, StrategyBooksConfig};
use tickvault_storage::live_order_events_persistence::LiveOrderEvent;
use tickvault_trading::brutex_host::engine::{
    BarInput, IntentKind, IntentSink, OrderNotice, StrategyEngine, TickInput,
};
use tickvault_trading::brutex_host::recipe::{ParamSnapshot, Recipe};
use tickvault_trading::brutex_host::{InstrumentKey, Refusal};
use tokio::sync::mpsc;
use tracing::{info, warn};

use super::chain::{ChainParams, ChainSetup, INTENT_SINK_CAPACITY, LiveFillChain};
use super::exit_rules::rules_from_settings;
use super::strategy_books::{BookMember, StopCause, StrategyBooks};
use super::strategy_books_state::{
    BooksWriter, LoadedBooks, STRATEGY_BOOKS_STATE_PATH, load_books,
};

/// Intents one strategy may return from one call.
const MEMBER_SINK: usize = INTENT_SINK_CAPACITY / MAX_STRATEGIES;
/// Candle sizes the chain can index, less its own hidden 1 s frame.
const MAX_FRAMES: usize = 254;

#[derive(Debug)]
struct Member<E> {
    engine: E,
    recipe: Recipe,
    snapshot: Option<ParamSnapshot>,
    universe: Vec<InstrumentKey>,
    /// This strategy's index of each of the desk's candle sizes.
    frames: Vec<Option<u8>>,
    sink: IntentSink,
    /// How many of `sink`'s turned-away intents the chain was told about.
    overflow_told: u64,
    /// Its last configuration was accepted.
    on: bool,
}

/// See the module docs.
#[derive(Debug)]
pub struct StrategyDesk<E> {
    members: Vec<Member<E>>,
    /// Bit `i` = member `i` trades the contract.
    wants: HashMap<InstrumentKey, u8, ahash::RandomState>,
}

/// A desk, the one setup the chain needs for all of it, and who was left out.
#[derive(Debug)]
pub struct BuiltDesk<E> {
    pub desk: StrategyDesk<E>,
    pub setup: ChainSetup,
    /// `(recipe name, why)`.
    pub refused: Vec<(String, String)>,
}

impl<E> StrategyDesk<E> {
    /// What the books need to know about each strategy, in slot order. A
    /// strategy missing from `config` has no loss limit, so it opens nothing.
    /// Cold.
    #[must_use]
    pub fn book_members(&self, config: &StrategyBooksConfig) -> Vec<BookMember> {
        self.members
            .iter()
            .map(|m| {
                let entry = config.entry(&m.recipe.name).map(|(_, e)| e);
                BookMember {
                    name: m.recipe.name.clone(),
                    version: m.recipe.version,
                    daily_loss_limit_rupees: entry.map_or(0, |e| e.daily_loss_limit_rupees),
                    entries_off: entry.is_some_and(|e| e.entries_off),
                }
            })
            .collect()
    }

    #[inline]
    fn wants(&self, key: &InstrumentKey) -> u8 {
        self.wants.get(key).copied().unwrap_or(0)
    }

    /// Every member's intents into the chain's sink: exits first, then
    /// entries, each in slot order. O(intents).
    fn hand_over(&mut self, out: &mut IntentSink) {
        if self.members.iter().all(|m| m.sink.intents().is_empty()) {
            return;
        }
        for exits in [true, false] {
            for (i, m) in self.members.iter().enumerate() {
                out.set_owner(u8::try_from(i).unwrap_or(u8::MAX));
                for (j, intent) in m.sink.intents().iter().enumerate() {
                    if (intent.kind == IntentKind::Exit) == exits {
                        // Never full: every member's list together fits.
                        match m.sink.rule_of(j) {
                            Some(rule) => out.push_by_rule(*intent, rule),
                            None => out.push(*intent),
                        };
                    }
                }
            }
        }
        for m in &mut self.members {
            // Past its own list: the chain counts and logs them, as it does
            // for one strategy. A sink that turned one away was full, so the
            // early return above never hides it.
            let lost = m.sink.overflowed();
            out.note_overflowed(lost.saturating_sub(m.overflow_told));
            m.overflow_told = lost;
            m.sink.clear();
        }
    }
}

impl<E: StrategyEngine> StrategyEngine for StrategyDesk<E> {
    /// Configures each strategy from its OWN recipe, snapshot and contracts;
    /// the chain's are the desk's union and are not used. One that refuses is
    /// switched off and logged.
    ///
    /// # Errors
    /// No strategy accepted its configuration.
    fn configure(
        &mut self,
        _recipe: &Recipe,
        _params: Option<&ParamSnapshot>,
        _universe: &[InstrumentKey],
    ) -> Result<(), Refusal> {
        let mut last = None;
        for m in &mut self.members {
            m.sink.clear();
            let r = m
                .engine
                .configure(&m.recipe, m.snapshot.as_ref(), &m.universe);
            m.on = r.is_ok();
            if let Err(e) = r {
                warn!(
                    code = ErrorCode::OrderReady01GateRefused.code_str(),
                    source = "strategy_desk_member_refused",
                    strategy = %m.recipe.name,
                    version = m.recipe.version,
                    error = %e,
                    "strategy desk: this paper strategy could not be configured and sits \
                     out; the others run"
                );
                m.engine.reset();
                last = Some(e);
            }
        }
        if self.members.iter().any(|m| m.on) {
            Ok(())
        } else {
            Err(last.unwrap_or_else(|| Refusal::Engine("no strategy".to_owned())))
        }
    }

    fn on_tick(&mut self, tick: &TickInput, out: &mut IntentSink) {
        let wants = self.wants(&tick.key);
        if wants == 0 {
            return;
        }
        for (i, m) in self.members.iter_mut().enumerate() {
            if m.on && wants & (1u8 << i) != 0 {
                m.engine.on_tick(tick, &mut m.sink);
            }
        }
        self.hand_over(out);
    }

    fn on_bar(&mut self, bar: &BarInput, out: &mut IntentSink) {
        let wants = self.wants(&bar.key);
        if wants == 0 {
            return;
        }
        for (i, m) in self.members.iter_mut().enumerate() {
            let frame = m.frames.get(usize::from(bar.timeframe)).copied().flatten();
            if m.on
                && wants & (1u8 << i) != 0
                && let Some(timeframe) = frame
            {
                m.engine
                    .on_bar(&BarInput { timeframe, ..*bar }, &mut m.sink);
            }
        }
        self.hand_over(out);
    }

    fn on_order_update(&mut self, notice: &OrderNotice) {
        if let Some(m) = self.members.get_mut(usize::from(notice.strategy))
            && m.on
        {
            m.engine.on_order_update(notice);
        }
    }

    /// The one strategy's, so the trade diary saves its candle values as it
    /// does without the desk. Empty with several: their columns differ. (Check
    /// files are replayed through each engine before it joins.)
    fn value_columns(&self) -> &[String] {
        match self.members.as_slice() {
            [only] => only.engine.value_columns(),
            _ => &[],
        }
    }

    fn bar_values(&self, key: InstrumentKey, timeframe: u8, out: &mut [f64]) -> bool {
        let [only] = self.members.as_slice() else {
            return false;
        };
        let frame = only.frames.get(usize::from(timeframe)).copied().flatten();
        only.on && frame.is_some_and(|tf| only.engine.bar_values(key, tf, out))
    }

    fn reset(&mut self) {
        for m in &mut self.members {
            m.engine.reset();
            m.sink.clear();
            m.on = false;
        }
    }
}

/// Why `setup` cannot join `joined`, whose names are `names`. O(contracts).
fn cannot_join(setup: &ChainSetup, joined: &ChainSetup, names: &[String]) -> Option<String> {
    if names.len() >= MAX_STRATEGIES {
        return Some(format!("only {MAX_STRATEGIES} strategies run at once"));
    }
    if names.contains(&setup.recipe.name) {
        return Some("a strategy of this name already runs".to_owned());
    }
    if setup.trading_day != joined.trading_day {
        return Some("its setup is for another day".to_owned());
    }
    let new_frames = setup
        .engine_frames_secs
        .iter()
        .filter(|f| !joined.engine_frames_secs.contains(f))
        .count();
    if joined.engine_frames_secs.len() + new_frames > MAX_FRAMES {
        return Some("too many candle sizes".to_owned());
    }
    setup
        .contracts
        .iter()
        .find(|(k, spec)| joined.contracts.get(*k).is_some_and(|have| have != *spec))
        .map(|(k, _)| {
            format!(
                "contract {} (segment {}) has different facts than another strategy's",
                k.security_id, k.exchange_segment
            )
        })
}

/// Builds a desk from strategies that each passed their own checks. The order
/// of `config` is the priority; a strategy it does not list goes last. A
/// strategy that cannot join is left out by name. Cold.
///
/// # Errors
/// Nobody could join.
pub fn build_desk<E>(
    mut strategies: Vec<(E, ChainSetup)>,
    config: &StrategyBooksConfig,
) -> anyhow::Result<BuiltDesk<E>> {
    strategies.sort_by_key(|(_, s)| {
        config
            .entry(&s.recipe.name)
            .map_or(usize::MAX, |(place, _)| place)
    });
    let Some((_, first)) = strategies.first() else {
        anyhow::bail!("strategy desk: no strategy was given");
    };
    let mut setup = ChainSetup {
        engine_frames_secs: Vec::new(),
        universe: Vec::new(),
        contracts: HashMap::new(),
        ..first.clone()
    };
    let mut names: Vec<String> = Vec::with_capacity(MAX_STRATEGIES);
    let mut refused = Vec::new();
    let mut joined: Vec<(E, ChainSetup)> = Vec::with_capacity(MAX_STRATEGIES);
    let mut wants: HashMap<InstrumentKey, u8, ahash::RandomState> =
        HashMap::with_hasher(ahash::RandomState::new());
    for (engine, theirs) in strategies {
        if let Some(why) = cannot_join(&theirs, &setup, &names) {
            refused.push((theirs.recipe.name, why));
            continue;
        }
        let bit = 1u8 << names.len();
        for f in &theirs.engine_frames_secs {
            if !setup.engine_frames_secs.contains(f) {
                setup.engine_frames_secs.push(*f);
            }
        }
        for key in &theirs.universe {
            let mask = wants.entry(*key).or_insert(0);
            if *mask == 0 {
                setup.universe.push(*key);
            }
            *mask |= bit;
        }
        for (k, spec) in &theirs.contracts {
            setup.contracts.insert(*k, spec.clone());
        }
        names.push(theirs.recipe.name.clone());
        joined.push((engine, theirs));
    }
    let members = joined
        .into_iter()
        .map(|(engine, s)| Member {
            engine,
            frames: setup
                .engine_frames_secs
                .iter()
                .map(|f| {
                    s.engine_frames_secs
                        .iter()
                        .position(|mine| mine == f)
                        .and_then(|i| u8::try_from(i).ok())
                })
                .collect(),
            recipe: s.recipe,
            snapshot: s.snapshot,
            universe: s.universe,
            sink: IntentSink::with_capacity(MEMBER_SINK),
            overflow_told: 0,
            on: false,
        })
        .collect();
    Ok(BuiltDesk {
        desk: StrategyDesk { members, wants },
        setup,
        refused,
    })
}

/// Splits off the strategies whose recipe lists other exit rules than the
/// first one's: the exit watch keeps ONE rule list for the whole chain, the
/// first strategy's, so another's stop or time rule would never be followed.
/// One whose rules cannot be read sits out itself and is never the first. The
/// order is the desk's own (`[strategy_books]`). Cold.
fn split_by_exit_rules<E>(
    strategies: Vec<(E, ChainSetup)>,
    config: &StrategyBooksConfig,
) -> (Vec<(E, ChainSetup)>, Vec<(String, String)>) {
    let place = |s: &ChainSetup| {
        config
            .entry(&s.recipe.name)
            .map_or(usize::MAX, |(place, _)| place)
    };
    let mut refused = Vec::new();
    let mut readable = Vec::with_capacity(strategies.len());
    for (engine, s) in strategies {
        match rules_from_settings(&s.recipe.settings) {
            Ok(rules) => readable.push((rules, (engine, s))),
            Err(why) => refused.push((s.recipe.name, why)),
        }
    }
    let first = readable
        .iter()
        .min_by_key(|(_, (_, s))| place(s))
        .map(|(rules, _)| rules.clone());
    let why = "with [live_fill.exit_watch] on, every strategy must list the same exit rules";
    let mut same = Vec::with_capacity(readable.len());
    for (rules, (engine, s)) in readable {
        if first.as_ref() == Some(&rules) {
            same.push((engine, s));
        } else {
            refused.push((s.recipe.name, why.to_owned()));
        }
    }
    (same, refused)
}

/// Names each strategy that sits out and why. Cold.
fn log_sitting_out(refused: &[(String, String)]) {
    for (name, why) in refused {
        warn!(
            code = ErrorCode::OrderReady01GateRefused.code_str(),
            source = "strategy_desk_member_refused",
            strategy = %name,
            reason = %why,
            "strategy desk: this paper strategy sits out today; the others run"
        );
    }
}

/// [`build_desk_chain_holding`] with nothing held outside the list.
#[cfg(test)]
fn build_desk_chain<E: StrategyEngine>(
    strategies: Vec<(E, ChainSetup)>,
    live_fill: &LiveFillConfig,
    config: &StrategyBooksConfig,
    now_ist_ns: i64,
    state: Option<&Path>,
) -> anyhow::Result<LiveFillChain<StrategyDesk<E>>> {
    build_desk_chain_holding(strategies, live_fill, config, now_ist_ns, state, |_| {
        Vec::new()
    })
}

/// A chain running every strategy that can join, each with its own book. With
/// `state`, what an earlier run of today saved is put back and every change is
/// saved from now on. `held_outside` names the contracts with an open paper
/// trade that left the desk's list: kept, so they can be priced and closed (as
/// `start_chain` does for one strategy). Cold, once at start.
///
/// # Errors
/// Nobody could join, the chain refused the setup, or the writer thread could
/// not be started.
fn build_desk_chain_holding<E: StrategyEngine>(
    strategies: Vec<(E, ChainSetup)>,
    live_fill: &LiveFillConfig,
    config: &StrategyBooksConfig,
    now_ist_ns: i64,
    state: Option<&Path>,
    held_outside: impl FnOnce(&[InstrumentKey]) -> Vec<InstrumentKey>,
) -> anyhow::Result<LiveFillChain<StrategyDesk<E>>> {
    let (strategies, other_rules) = if live_fill.exit_watch.enabled {
        split_by_exit_rules(strategies, config)
    } else {
        (strategies, Vec::new())
    };
    log_sitting_out(&other_rules);
    let BuiltDesk {
        desk,
        setup,
        refused,
    } = build_desk(strategies, config)?;
    log_sitting_out(&refused);
    let day = crate::trade_safety::ist_day_of_ist_nanos(now_ist_ns);
    // The books follow the held contracts too, in the chain's own order (the
    // list, then what is only held): a trade a strategy opened earlier today
    // keeps its owner and its score instead of stopping that strategy.
    let held = held_outside(&setup.universe);
    let mut followed = setup.universe.clone();
    for k in &held {
        if !followed.contains(k) {
            followed.push(*k);
        }
    }
    let mut books = StrategyBooks::new(
        &desk.book_members(config),
        &followed,
        |k| setup.contracts.get(k).map(|c| c.symbol.as_str()),
        day,
    );
    if let Some(path) = state {
        match load_books(path, day) {
            LoadedBooks::Absent | LoadedBooks::OtherDay => {}
            LoadedBooks::Today(saved) => {
                info!(
                    positions = saved.holdings.len(),
                    "strategy books: carried on from earlier today"
                );
                books.restore(&saved);
            }
            LoadedBooks::Unreadable(why) => {
                let aside = path.with_extension("unreadable");
                let kept = std::fs::rename(path, &aside).is_ok();
                // APPROVED: a failed READ, not a write; the file is kept aside and entries stop.
                warn!(
                    code = ErrorCode::OrderReady01GateRefused.code_str(),
                    source = "strategy_books_unreadable",
                    reason = %why,
                    kept_as = %aside.display(),
                    kept,
                    "strategy books: today's saved books could not be read, so no strategy \
                     opens a new paper trade today; closing still works"
                );
                books.stop_all(StopCause::StateUnreadable);
            }
        }
        books = books.with_writer(BooksWriter::start(path.to_path_buf())?);
    }
    let params = ChainParams::from(live_fill);
    let mut chain = LiveFillChain::new_holding(desk, setup, &held, params, now_ist_ns)?;
    chain.attach_strategy_books(books);
    Ok(chain)
}

/// [`super::start_chain`] for one or more strategies with their own books.
/// Cold, once per process.
///
/// # Errors
/// As `build_desk_chain_holding`, or the chain thread could not be started.
// TEST-EXEMPT: glue — build_desk_chain_holding is tested; start_built_chain is the body of start_chain, tested by test_start_chain_spawns_the_thread_and_take_tap_sender_take_paper_link (its process-wide slots allow one test).
pub fn start_desk<E: StrategyEngine + Send + 'static>(
    strategies: Vec<(E, ChainSetup)>,
    live_fill: &LiveFillConfig,
    config: &StrategyBooksConfig,
    events_tx: mpsc::Sender<LiveOrderEvent>,
    now_ist_ns: i64,
) -> anyhow::Result<()> {
    let chain = build_desk_chain_holding(
        strategies,
        live_fill,
        config,
        now_ist_ns,
        Some(Path::new(STRATEGY_BOOKS_STATE_PATH)),
        |universe| super::held_from_last_run(live_fill, universe, now_ist_ns),
    )?;
    super::start_built_chain(chain, live_fill, events_tx)
}

#[cfg(test)]
#[path = "strategy_desk_tests.rs"]
mod tests;
