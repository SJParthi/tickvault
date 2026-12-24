//! Paper orders for a contract the strategy names by a rule ("CE ATM").
//!
//! The signal is a closed bar of the UNDERLYING. An ENTRY is turned into the
//! one listed contract the rule names at that bar's close
//! (`brutex_host::strike_rule`), then goes through [`LiveFillChain::decide`]
//! like any other order, priced on that contract's own last second. The rule,
//! the spot and the strike are written on the order's Decision row.
//!
//! An EXIT is never looked up again: the spot has moved, so the rule may name
//! another contract by now. It closes the contracts that entries with the same
//! underlying and rule opened, whatever the strike lists or limits say. It is
//! priced on the contract's last second alone, so nothing earlier in the
//! signal's candle can hold it back.
//!
//! One contract belongs to one rule at a time: a rule that names a contract
//! already held for another rule (or bought by its id) is refused, and once it
//! is flat the next rule to buy it takes it over. Otherwise one rule's exit
//! would close another's shares.
//!
//! Limit: a late price that reaches the UNDERLYING's candle after the order is
//! held no longer cancels it (the held order watches its own contract).
//!
//! Per order, not per tick: one binary search over the strikes, at most 51
//! quote reads (premium rules only), and a scan of at most [`MAX_RULE_LEGS`]
//! contracts for an exit.

use tickvault_common::price_precision::f32_to_f64_clean;
use tickvault_storage::live_order_events_persistence::LiveOrderEventKind;
use tickvault_trading::brutex_host::InstrumentKey;
use tickvault_trading::brutex_host::engine::{IntentKind, OrderIntent, Side, StrategyEngine};
use tickvault_trading::brutex_host::live_candles::ClosedBar;
use tickvault_trading::brutex_host::strike_rule::{
    ContractRule, LegQuote, RulePick, RuleRefusal, StrikeBook,
};
use tickvault_trading::brutex_host::worst_fill::rupees_to_paise;

use crate::restart_holding::rule_note;

use super::{
    ChainOutput, LiveFillChain, NANOS_PER_SEC, REASON_DAY_VOLUME_UNKNOWN, REASON_FEED_TIME_ALARM,
    REASON_FIRST_BAR_PARTIAL, REASON_LATE_PRICE,
};

/// Contracts one day may open by rule. Past it a NEW contract is refused, so
/// an exit always finds every contract it has to close.
pub(super) const MAX_RULE_LEGS: usize = 64;

/// Prefix of the refusal reason on the order's Reject row.
const REFUSED_PREFIX: &str = "strike_rule:";

/// A contract opened by rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct RuleLeg {
    underlying: InstrumentKey,
    rule: ContractRule,
    key: InstrumentKey,
}

/// A rule resolved at one bar: the contract, its last price, and what the
/// choice was made on.
struct Resolved {
    pick: RulePick,
    /// The contract's own last 1 s close, rupees.
    close: f64,
    spot_paise: i64,
    spot_age_secs: i64,
}

/// The signal's bar as the chosen contract's: same candle, that contract's own
/// last price.
fn bar_of(bar: &ClosedBar, key: InstrumentKey, close: f64) -> ClosedBar {
    ClosedBar {
        key,
        open: close,
        high: close,
        low: close,
        close,
        volume: 0,
        ..*bar
    }
}

impl<E: StrategyEngine> LiveFillChain<E> {
    /// Gives the chain the day's strike lists. `None` refuses every entry
    /// named by a rule (`strike_rules_off`). Cold, before the thread starts.
    pub fn set_strike_book(&mut self, book: Option<StrikeBook>) {
        self.strikes = book;
    }

    /// One intent that names its contract by rule, on the underlying's bar.
    pub(super) fn decide_by_rule(
        &mut self,
        intent: &OrderIntent,
        rule: ContractRule,
        bar: &ClosedBar,
    ) {
        if intent.key != bar.key {
            self.refuse_unplaced(intent, Some(bar), "intent_for_other_instrument");
            return;
        }
        if intent.kind == IntentKind::Exit {
            self.exit_by_rule(intent, rule, bar);
            return;
        }
        let first_row = self.outbox.len();
        // Gate A of `decide`, read first here too: while today's feed-time
        // alarm is on, every blocked entry carries that one reason.
        if self.safety.blocked_on(self.day).is_some() {
            self.counters.entries_blocked_feed_time =
                self.counters.entries_blocked_feed_time.saturating_add(1);
            self.refuse_unplaced(intent, Some(bar), REASON_FEED_TIME_ALARM);
            self.note_on_decision(first_row, format!("rule={rule}"));
            return;
        }
        // The chosen contract's own candle is checked by `decide`; the candle
        // the signal came from is the underlying's.
        if let Some(why) = self.signal_bar_doubt(bar) {
            if why == REASON_LATE_PRICE {
                self.counters.late_price_skipped =
                    self.counters.late_price_skipped.saturating_add(1);
            }
            self.refuse_unplaced(intent, Some(bar), why);
            self.note_on_decision(first_row, format!("rule={rule}"));
            return;
        }
        let note = match self.resolve_rule(intent, rule, bar) {
            Err(why) => {
                let reason = format!("{REFUSED_PREFIX}{}", why.as_str());
                self.refuse_unplaced(intent, Some(bar), &reason);
                format!("rule={rule}")
            }
            Ok(r) => {
                let held = self.counters.held;
                let on_leg = OrderIntent {
                    key: r.pick.key,
                    ..*intent
                };
                self.signal_ki = self.key_index(&bar.key);
                self.decide(&on_leg, &bar_of(bar, r.pick.key, r.close));
                self.signal_ki = None;
                let leg = RuleLeg {
                    underlying: intent.key,
                    rule,
                    key: r.pick.key,
                };
                if self.counters.held > held && !self.rule_legs.contains(&leg) {
                    // `resolve_rule` found it flat: whoever held it is done.
                    self.rule_legs.retain(|l| l.key != leg.key);
                    self.rule_legs.push(leg);
                }
                let under = self.restart.enabled().then_some(intent.key);
                format!(
                    "{}spot={};spot_age_secs={};atm={};strike={};expiry={}",
                    rule_note(rule, under),
                    r.spot_paise,
                    r.spot_age_secs,
                    r.pick.atm_paise,
                    r.pick.strike_paise,
                    r.pick.expiry_ymd
                )
            }
        };
        self.note_on_decision(first_row, note);
    }

    /// A trade from before a restart was opened by `rule` on `underlying`: the
    /// rule's exit has to find it. Cold, at most one per trade handed over.
    pub(super) fn restore_rule_leg(
        &mut self,
        underlying: InstrumentKey,
        rule: ContractRule,
        key: InstrumentKey,
    ) {
        self.rule_legs.retain(|l| l.key != key);
        self.rule_legs.push(RuleLeg {
            underlying,
            rule,
            key,
        });
    }

    /// Why the underlying's candle cannot be traded on: the same three checks
    /// `decide` makes on the candle of an ordinary order. O(1).
    fn signal_bar_doubt(&self, bar: &ClosedBar) -> Option<&'static str> {
        let Some(ki) = self.key_index(&bar.key).map(|ki| ki as usize) else {
            return Some("instrument_not_in_universe");
        };
        let late = &self.late_bucket[ki * self.frames_secs.len() + bar.frame_index as usize];
        if bar.bucket_open_secs < self.first_seen_secs[ki] {
            Some(REASON_FIRST_BAR_PARTIAL)
        } else if self.volume_unknown[ki] {
            Some(REASON_DAY_VOLUME_UNKNOWN)
        } else if late.contains(bar.bucket_open_secs) {
            Some(REASON_LATE_PRICE)
        } else {
            None
        }
    }

    /// Writes how the contract was chosen on the Decision row this order just
    /// queued. At most two rows.
    fn note_on_decision(&mut self, first_row: usize, note: String) {
        let decision = self
            .outbox
            .iter_mut()
            .skip(first_row)
            .find_map(|o| match o {
                ChainOutput::Event(e) if e.event == LiveOrderEventKind::Decision => Some(e),
                _ => None,
            });
        if let Some(e) = decision {
            // After whatever is there: a restart reads the stop back from it.
            e.reason = Some(match e.reason.take() {
                Some(r) => format!("{r};{note}"),
                None => note,
            });
        }
    }

    /// The contract the rule names now, or why none can be used.
    fn resolve_rule(
        &self,
        intent: &OrderIntent,
        rule: ContractRule,
        bar: &ClosedBar,
    ) -> Result<Resolved, RuleRefusal> {
        let book = self.strikes.as_ref().ok_or(RuleRefusal::RulesOff)?;
        let limits = book.limits();
        let max_age = i64::from(limits.max_price_age_secs);
        if max_age == 0 {
            return Err(RuleRefusal::LimitsNotSet);
        }
        let ladder = book.ladder(&bar.key).ok_or(RuleRefusal::NoStrikeList)?;
        let spot_paise = rupees_to_paise(bar.close).map_err(|_| RuleRefusal::NoSpot)?;
        // Both ages count back from the candle's last second.
        let last_sec = bar.bucket_end_secs.saturating_sub(1);
        let spot_age_secs = last_sec.saturating_sub(bar.last_tick_exchange_secs).max(0);
        if spot_age_secs > max_age {
            return Err(RuleRefusal::StaleSpot);
        }
        let pick = ladder.pick(
            &rule,
            intent.side == Side::Buy,
            spot_paise,
            &limits,
            |key| self.leg_quote(&key),
        )?;
        let ki = self
            .key_index(&pick.key)
            .map(|ki| ki as usize)
            .filter(|ki| {
                self.first_seen_secs
                    .get(*ki)
                    .is_some_and(|s| *s != i64::MAX)
            })
            .ok_or(RuleRefusal::NotStreaming)?;
        let last = self
            .last_second
            .get(ki)
            .copied()
            .flatten()
            .ok_or(RuleRefusal::NotTradedToday)?;
        if last_sec.saturating_sub(last.bar.sec) > max_age {
            return Err(RuleRefusal::StalePrice);
        }
        let leg = RuleLeg {
            underlying: intent.key,
            rule,
            key: pick.key,
        };
        if !self.rule_legs.contains(&leg) {
            if self.in_use(ki) {
                return Err(RuleRefusal::OpenElsewhere);
            }
            let known = self.rule_legs.iter().any(|l| l.key == leg.key);
            if !known && self.rule_legs.len() >= MAX_RULE_LEGS {
                return Err(RuleRefusal::TooManyRuleContracts);
            }
        }
        Ok(Resolved {
            pick,
            close: last.close,
            spot_paise,
            spot_age_secs,
        })
    }

    /// Whether instrument `ki` has a paper position, an order still held, or
    /// one sent whose result is not back yet. O(1).
    fn in_use(&self, ki: usize) -> bool {
        self.net_shares.get(ki).is_some_and(|n| *n != 0)
            || self.inflight.get(ki).is_some_and(|n| *n != 0)
            || u32::try_from(ki).is_ok_and(|ki| self.pending.has_held(ki))
    }

    /// The best bid and ask the chain last saw for a contract that traded
    /// today. One hash probe, O(1).
    fn leg_quote(&self, key: &InstrumentKey) -> Option<LegQuote> {
        let ki = self.key_index(key)? as usize;
        self.last_second.get(ki).copied().flatten()?;
        let q = self.quotes.get(ki)?;
        let paise = |v: f32, qty: u32| {
            if qty == 0 {
                return None;
            }
            rupees_to_paise(f32_to_f64_clean(v)).ok()
        };
        Some(LegQuote {
            bid_paise: paise(q.bid, q.bid_qty)?,
            ask_paise: paise(q.ask, q.ask_qty)?,
            age_secs: self.now_ns.saturating_sub(q.at_ns).max(0) / NANOS_PER_SEC,
        })
    }

    /// Closes what the same rule on the same underlying opened. One order per
    /// contract still held; `decide` cuts each to what is held.
    fn exit_by_rule(&mut self, intent: &OrderIntent, rule: ContractRule, bar: &ClosedBar) {
        let mut asked = false;
        // The candle is the underlying's; of the contract's own time only the
        // last second is used, so only a doubt about that second may stop it.
        let last_second = ClosedBar {
            frame_index: 0,
            frame_secs: 1,
            bucket_open_secs: bar.bucket_end_secs.saturating_sub(1),
            ..*bar
        };
        for i in 0..self.rule_legs.len() {
            let leg = self.rule_legs[i];
            if leg.underlying != intent.key || leg.rule != rule {
                continue;
            }
            let Some(ki) = self.key_index(&leg.key) else {
                continue;
            };
            let open = self.net_shares[ki as usize] != 0
                || self.pending.held_entry_qty(ki, Side::Buy) > 0
                || self.pending.held_entry_qty(ki, Side::Sell) > 0;
            if !open {
                continue;
            }
            asked = true;
            let close = self.last_second[ki as usize].map_or(0.0, |l| l.close);
            let on_leg = OrderIntent {
                key: leg.key,
                ..*intent
            };
            let first_row = self.outbox.len();
            self.decide_strategy_order(&on_leg, &bar_of(&last_second, leg.key, close));
            self.note_on_decision(first_row, format!("exit_of_rule={rule}"));
        }
        if !asked {
            self.refuse_unplaced(intent, Some(bar), "exit_without_position");
        }
    }
}

#[cfg(test)]
#[path = "rule_orders_tests.rs"]
mod tests;
