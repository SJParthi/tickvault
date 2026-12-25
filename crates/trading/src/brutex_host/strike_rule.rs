//! Turns a rule the strategy names ("CE ATM", "PE ITM-1", "the call nearest
//! Rs 50") into the one listed contract it means, or a named refusal.
//!
//! WHICH rule to use, and when, stays the strategy's (rule
//! `brutex-strategy-host-2026-10-29.md`). This module only looks the rule up in
//! the day's list of real strikes. It never guesses: whatever is not known is
//! refused by name.
//!
//! # The rule text
//!
//! | Text | Means |
//! |---|---|
//! | `CE ATM` | the call at the listed strike nearest the spot |
//! | `PE ITM-1` | the put one listed strike into the money |
//! | `CE OTM+2` | the call two listed strikes out of the money |
//! | `CE PREMIUM 5000 MISS 500` | the call priced nearest 5000 paise, at most 500 paise away |
//!
//! `DELTA` is refused (`delta_needs_live_greeks`): nothing here solves a
//! volatility. Steps go at most [`MAX_RUNGS_EACH_SIDE`] from the money.
//!
//! # brutex's published behaviour matched here, and where this differs
//!
//! - A spot exactly between two strikes takes the HIGHER one
//!   (`costs::strike::at_the_money`), and `ITM-1`/`OTM+1` count from that
//!   strike, further out of the money being up for a call and down for a put
//!   (`costs::strike::strike_at`). Steps carry brutex `costs`' sign: into the
//!   money is negative.
//! - brutex counts on a fixed grid, for NIFTY and BANKNIFTY only. Here the
//!   count runs along the strikes really listed, so shares work too. Where the
//!   grid is known ([`strike_step_paise`]) both answers are worked out and a
//!   difference is refused (`differs_from_the_fixed_grid`): a missing strike
//!   can never quietly shift an order away from the backtest.
//! - brutex's index-options tool has its own rule (nearest strictly
//!   in-the-money strike that already traded and fits one order). It is a
//!   different rule and is not offered here.
//! - brutex has no premium rule. The one here, its tie (the higher strike) and
//!   its limits are ours until brutex publishes one.
//!
//! # Cost
//!
//! Nothing per tick. Per order: one binary search, O(log strikes), then O(1)
//! for a step rule or at most 2 x [`MAX_RUNGS_EACH_SIDE`] + 1 quote reads for a
//! premium rule. No allocation. Building a list is O(strikes log strikes),
//! once, before the open.

// O(1) EXEMPT: begin — once per paper order, never per tick; the bounds are in the module docs. Lists are built once before the open.
use std::collections::{BTreeMap, HashMap};

use tickvault_common::moneyness::{OptionLeg, atm_strike_paise, strike_step_paise};

use super::InstrumentKey;

/// The furthest step from the money a rule may name, and the premium search's
/// reach each side. 25 is the owner's subscribed window for share options, so
/// nothing further is streaming there.
pub const MAX_RUNGS_EACH_SIDE: usize = 25;

/// No strike, spot or premium is above this (Rs 1 crore), so no sum here can
/// overflow.
const MAX_PAISE: i64 = 1_000_000_000;

/// How the strike is chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StrikeRule {
    /// Listed strikes from the money: negative into it, 0 at it, positive out
    /// of it.
    Steps(i8),
    /// The contract whose price is nearest `target_paise`, at most
    /// `max_miss_paise` away.
    Premium {
        target_paise: i64,
        max_miss_paise: i64,
    },
}

/// Call or put, and how its strike is chosen. The expiry is always the one
/// tickvault streams for that underlying.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ContractRule {
    pub leg: OptionLeg,
    pub strike: StrikeRule,
}

/// Why a rule named no contract. Not knowing is a reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RuleRefusal {
    RulesOff,
    BadRule,
    DeltaNeedsGreeks,
    LimitsNotSet,
    NoStrikeList,
    NoSpot,
    StaleSpot,
    SpotOffTheList,
    PastTheLastStrike,
    LegNotListed,
    DiffersFromGrid,
    NotStreaming,
    NotTradedToday,
    StalePrice,
    NoPremiumNearTarget,
    NearerStrikeUnpriced,
    TooManyRuleContracts,
    /// The contract is already held for something other than this rule, so an
    /// exit could not tell whose shares it closes.
    OpenElsewhere,
}

impl RuleRefusal {
    pub const ALL: [Self; 18] = [
        Self::RulesOff,
        Self::BadRule,
        Self::DeltaNeedsGreeks,
        Self::LimitsNotSet,
        Self::NoStrikeList,
        Self::NoSpot,
        Self::StaleSpot,
        Self::SpotOffTheList,
        Self::PastTheLastStrike,
        Self::LegNotListed,
        Self::DiffersFromGrid,
        Self::NotStreaming,
        Self::NotTradedToday,
        Self::StalePrice,
        Self::NoPremiumNearTarget,
        Self::NearerStrikeUnpriced,
        Self::TooManyRuleContracts,
        Self::OpenElsewhere,
    ];

    /// The reason text on the refused order's row and in the check file.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RulesOff => "strike_rules_off",
            Self::BadRule => "bad_rule",
            Self::DeltaNeedsGreeks => "delta_needs_live_greeks",
            Self::LimitsNotSet => "strike_limits_not_set",
            Self::NoStrikeList => "no_strike_list",
            Self::NoSpot => "no_spot",
            Self::StaleSpot => "spot_too_old",
            Self::SpotOffTheList => "spot_off_the_list",
            Self::PastTheLastStrike => "past_the_last_strike",
            Self::LegNotListed => "leg_not_listed",
            Self::DiffersFromGrid => "differs_from_the_fixed_grid",
            Self::NotStreaming => "contract_not_streaming",
            Self::NotTradedToday => "contract_not_traded_today",
            Self::StalePrice => "contract_price_too_old",
            Self::NoPremiumNearTarget => "no_premium_near_target",
            Self::NearerStrikeUnpriced => "nearer_strike_unpriced",
            Self::TooManyRuleContracts => "too_many_rule_contracts",
            Self::OpenElsewhere => "contract_open_elsewhere",
        }
    }
}

/// `1`..=[`MAX_RUNGS_EACH_SIDE`] written plainly (no sign, no leading zero).
fn step_count(digits: &str) -> Option<i8> {
    if digits.starts_with('0') || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits
        .parse::<i8>()
        .ok()
        .filter(|n| *n >= 1 && usize::from(n.unsigned_abs()) <= MAX_RUNGS_EACH_SIDE)
}

fn paise(text: Option<&str>, least: i64) -> Option<i64> {
    let text = text.filter(|t| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()))?;
    text.parse::<i64>()
        .ok()
        .filter(|v| (least..=MAX_PAISE).contains(v))
}

impl ContractRule {
    /// Reads the rule text of the module docs. O(length).
    ///
    /// # Errors
    /// `DeltaNeedsGreeks` for a delta rule, `BadRule` for anything else that is
    /// not exactly one of the forms.
    pub fn parse(text: &str) -> Result<Self, RuleRefusal> {
        let mut words = text.split_ascii_whitespace();
        let leg = words
            .next()
            .and_then(OptionLeg::parse)
            .ok_or(RuleRefusal::BadRule)?;
        let strike = match words.next().ok_or(RuleRefusal::BadRule)? {
            "ATM" => Some(StrikeRule::Steps(0)),
            "DELTA" => return Err(RuleRefusal::DeltaNeedsGreeks),
            "PREMIUM" => {
                let target = paise(words.next(), 1);
                let named = words.next() == Some("MISS");
                match (target, named, paise(words.next(), 0)) {
                    (Some(target_paise), true, Some(max_miss_paise)) => Some(StrikeRule::Premium {
                        target_paise,
                        max_miss_paise,
                    }),
                    _ => None,
                }
            }
            step => step
                .strip_prefix("ITM-")
                .and_then(step_count)
                .map(|n| -n)
                .or_else(|| step.strip_prefix("OTM+").and_then(step_count))
                .map(StrikeRule::Steps),
        };
        match (strike, words.next()) {
            (Some(strike), None) => Ok(Self { leg, strike }),
            _ => Err(RuleRefusal::BadRule),
        }
    }
}

impl std::fmt::Display for ContractRule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ", self.leg.as_str())?;
        match self.strike {
            StrikeRule::Steps(0) => f.write_str("ATM"),
            StrikeRule::Steps(n) if n < 0 => write!(f, "ITM-{}", n.unsigned_abs()),
            StrikeRule::Steps(n) => write!(f, "OTM+{n}"),
            StrikeRule::Premium {
                target_paise,
                max_miss_paise,
            } => write!(f, "PREMIUM {target_paise} MISS {max_miss_paise}"),
        }
    }
}

/// The safety limits of a pick. 0 means "not set", and an unset limit refuses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RuleLimits {
    /// Oldest spot, last trade or quote a pick may use, seconds.
    pub max_price_age_secs: u32,
    /// Widest bid-ask gap a premium pick may use, basis points of the ask.
    pub max_spread_bps: u32,
}

/// A contract's best bid and ask.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LegQuote {
    pub bid_paise: i64,
    pub ask_paise: i64,
    pub age_secs: i64,
}

impl LegQuote {
    /// The price an order would pay (the ask) or get (the bid), when both
    /// sides are there, fresh and close enough. O(1).
    fn usable_price(self, buying: bool, limits: &RuleLimits) -> Option<i64> {
        let sane = self.bid_paise >= 1
            && self.ask_paise >= self.bid_paise
            && self.ask_paise <= MAX_PAISE
            && self.age_secs >= 0
            && self.age_secs <= i64::from(limits.max_price_age_secs)
            && (self.ask_paise - self.bid_paise) * 10_000
                <= i64::from(limits.max_spread_bps) * self.ask_paise;
        sane.then_some(if buying {
            self.ask_paise
        } else {
            self.bid_paise
        })
    }
}

/// One contract of the day's file, as a strike list needs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ListedLeg {
    pub strike_paise: i64,
    pub leg: OptionLeg,
    /// `None` when the file does not say which contract the id is: the strike
    /// still counts as a step, and picking it is refused.
    pub security_id: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Rung {
    strike_paise: i64,
    ce: Option<u64>,
    pe: Option<u64>,
}

impl Rung {
    const fn id(&self, leg: OptionLeg) -> Option<u64> {
        match leg {
            OptionLeg::Ce => self.ce,
            OptionLeg::Pe => self.pe,
        }
    }
}

/// The listed strikes of one underlying and expiry, lowest first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StrikeLadder {
    segment: u8,
    expiry_ymd: u32,
    grid_step_paise: Option<i64>,
    rungs: Vec<Rung>,
}

/// The contract a rule named.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RulePick {
    pub key: InstrumentKey,
    pub strike_paise: i64,
    pub atm_paise: i64,
    pub expiry_ymd: u32,
}

/// What the file says about one strike's call or put while a list is built.
#[derive(Clone, Copy, Default)]
struct Slot {
    id: Option<u64>,
    /// Two different ids, or one that is not known: no contract.
    doubt: bool,
}

impl StrikeLadder {
    /// Builds the list. `underlying` (as the file spells it) only looks up the
    /// fixed grid brutex counts on. `None` with fewer than two strikes: a gap,
    /// and so "at the money", cannot be judged. Cold, O(legs log legs).
    #[must_use]
    pub fn new(
        underlying: &str,
        segment: u8,
        expiry_ymd: u32,
        legs: impl IntoIterator<Item = ListedLeg>,
    ) -> Option<Self> {
        let mut strikes: BTreeMap<i64, [Slot; 2]> = BTreeMap::new();
        for l in legs {
            if !(1..=MAX_PAISE).contains(&l.strike_paise) {
                continue;
            }
            let pair = strikes.entry(l.strike_paise).or_default();
            let slot = match l.leg {
                OptionLeg::Ce => &mut pair[0],
                OptionLeg::Pe => &mut pair[1],
            };
            match (slot.id, l.security_id) {
                (None, Some(id)) => slot.id = Some(id),
                (Some(held), Some(id)) if held == id => {}
                _ => slot.doubt = true,
            }
        }
        let known = |s: Slot| if s.doubt { None } else { s.id };
        let rungs: Vec<Rung> = strikes
            .into_iter()
            .map(|(strike_paise, [ce, pe])| Rung {
                strike_paise,
                ce: known(ce),
                pe: known(pe),
            })
            .collect();
        (rungs.len() >= 2).then(|| Self {
            segment,
            expiry_ymd,
            grid_step_paise: strike_step_paise(underlying),
            rungs,
        })
    }

    /// The strikes, lowest first.
    pub fn strikes(&self) -> impl Iterator<Item = i64> + '_ {
        self.rungs.iter().map(|r| r.strike_paise)
    }

    #[must_use]
    pub const fn expiry_ymd(&self) -> u32 {
        self.expiry_ymd
    }

    /// The fixed grid brutex counts on, when there is one for this underlying.
    #[must_use]
    pub const fn grid_step_paise(&self) -> Option<i64> {
        self.grid_step_paise
    }

    /// Strikes without a known call or without a known put.
    #[must_use]
    pub fn one_sided(&self) -> usize {
        self.rungs
            .iter()
            .filter(|r| r.ce.is_none() || r.pe.is_none())
            .count()
    }

    /// Which of [`Self::strikes`], counted from 0 at the lowest, is at the
    /// money for `spot_paise`: the nearest listed one, a tie taking the higher
    /// (brutex `costs::strike::at_the_money`). For a display that counts steps
    /// along this same list. O(log strikes).
    ///
    /// # Errors
    /// `NoSpot` for a spot outside the accepted range, `SpotOffTheList` for one
    /// beyond the listed strikes.
    pub fn at_the_money_index(&self, spot_paise: i64) -> Result<usize, RuleRefusal> {
        if !(1..=MAX_PAISE).contains(&spot_paise) {
            return Err(RuleRefusal::NoSpot);
        }
        self.atm_index(spot_paise)
    }

    /// Index of the listed strike nearest `spot`; a tie takes the higher one.
    /// A spot further outside the list than half its end gap has no
    /// at-the-money strike. O(log strikes).
    fn atm_index(&self, spot: i64) -> Result<usize, RuleRefusal> {
        let at = self.rungs.partition_point(|r| r.strike_paise < spot);
        let strike = |i: usize| self.rungs.get(i).map(|r| r.strike_paise);
        let below = at.checked_sub(1).and_then(strike);
        match (below, strike(at)) {
            (Some(lo), Some(hi)) => Ok(if hi - spot <= spot - lo { at } else { at - 1 }),
            // Below the lowest strike: halfway to the next one down still
            // rounds up to it.
            (None, Some(lowest)) => {
                let gap = strike(1).map_or(0, |next| next - lowest);
                if 2 * (lowest - spot) <= gap {
                    Ok(0)
                } else {
                    Err(RuleRefusal::SpotOffTheList)
                }
            }
            // Above the highest: halfway already belongs to the next one up.
            (Some(highest), None) => {
                let gap = at
                    .checked_sub(2)
                    .and_then(strike)
                    .map_or(0, |prev| highest - prev);
                if 2 * (spot - highest) < gap {
                    Ok(at - 1)
                } else {
                    Err(RuleRefusal::SpotOffTheList)
                }
            }
            (None, None) => Err(RuleRefusal::NoStrikeList),
        }
    }

    /// The contract `rule` names at `spot_paise`. `buying` decides the side of
    /// the quote a premium rule compares; `quote` answers the best bid and ask
    /// of one contract, or `None` when there is none.
    ///
    /// The answer is a listed contract. Whether it is streaming, and how old
    /// its last trade is, is the caller's to check.
    ///
    /// # Errors
    /// The first reason no contract can be named.
    pub fn pick(
        &self,
        rule: &ContractRule,
        buying: bool,
        spot_paise: i64,
        limits: &RuleLimits,
        quote: impl Fn(InstrumentKey) -> Option<LegQuote>,
    ) -> Result<RulePick, RuleRefusal> {
        if !(1..=MAX_PAISE).contains(&spot_paise) {
            return Err(RuleRefusal::NoSpot);
        }
        let atm = self.atm_index(spot_paise)?;
        let at = match rule.strike {
            StrikeRule::Steps(steps) => self.step_index(atm, rule.leg, steps, spot_paise)?,
            StrikeRule::Premium {
                target_paise,
                max_miss_paise,
            } => {
                if limits.max_price_age_secs == 0 || limits.max_spread_bps == 0 {
                    return Err(RuleRefusal::LimitsNotSet);
                }
                let price = |i: usize| {
                    let id = self.rungs.get(i)?.id(rule.leg)?;
                    quote(self.key(id))?.usable_price(buying, limits)
                };
                self.premium_index(atm, rule.leg, target_paise, max_miss_paise, price)?
            }
        };
        let rung = self.rungs.get(at).ok_or(RuleRefusal::PastTheLastStrike)?;
        let id = rung.id(rule.leg).ok_or(RuleRefusal::LegNotListed)?;
        Ok(RulePick {
            key: self.key(id),
            strike_paise: rung.strike_paise,
            atm_paise: self.rungs.get(atm).map_or(0, |r| r.strike_paise),
            expiry_ymd: self.expiry_ymd,
        })
    }

    const fn key(&self, security_id: u64) -> InstrumentKey {
        InstrumentKey {
            security_id,
            exchange_segment: self.segment,
        }
    }

    /// `steps` listed strikes from the money, checked against the fixed grid
    /// where there is one. O(1).
    fn step_index(
        &self,
        atm: usize,
        leg: OptionLeg,
        steps: i8,
        spot: i64,
    ) -> Result<usize, RuleRefusal> {
        // Out of the money is up for a call, down for a put.
        let up = match leg {
            OptionLeg::Ce => i64::from(steps),
            OptionLeg::Pe => -i64::from(steps),
        };
        let away = usize::try_from(up.unsigned_abs()).unwrap_or(usize::MAX);
        if away > MAX_RUNGS_EACH_SIDE {
            return Err(RuleRefusal::BadRule);
        }
        let at = if up < 0 {
            atm.checked_sub(away)
        } else {
            atm.checked_add(away)
        }
        .filter(|i| *i < self.rungs.len())
        .ok_or(RuleRefusal::PastTheLastStrike)?;
        if let Some(step) = self.grid_step_paise {
            let on_grid = atm_strike_paise(spot, step).map(|a| a + up * step);
            if on_grid != self.rungs.get(at).map(|r| r.strike_paise) {
                return Err(RuleRefusal::DiffersFromGrid);
            }
        }
        Ok(at)
    }

    /// The strike within [`MAX_RUNGS_EACH_SIDE`] of the money whose price is
    /// nearest the target; a tie takes the higher strike.
    ///
    /// Premiums fall as a call's strike rises and rise with a put's, so when
    /// the best is dearer than the target the next strike out could be nearer
    /// (cheaper: the next one in). If that strike is listed but has no usable
    /// price, or lies past the search, the best is not known to be the
    /// nearest, and the pick is refused. O([`MAX_RUNGS_EACH_SIDE`]).
    fn premium_index(
        &self,
        atm: usize,
        leg: OptionLeg,
        target: i64,
        max_miss: i64,
        price: impl Fn(usize) -> Option<i64>,
    ) -> Result<usize, RuleRefusal> {
        let lo = atm.saturating_sub(MAX_RUNGS_EACH_SIDE);
        let hi = atm
            .saturating_add(MAX_RUNGS_EACH_SIDE)
            .min(self.rungs.len().saturating_sub(1));
        let mut best: Option<(i64, usize, i64)> = None;
        for i in lo..=hi {
            let Some(p) = price(i) else { continue };
            let miss = p.saturating_sub(target).saturating_abs();
            if best.is_none_or(|(b, _, _)| miss <= b) {
                best = Some((miss, i, p));
            }
        }
        let (miss, at, p) = best.ok_or(RuleRefusal::NoPremiumNearTarget)?;
        if miss > max_miss {
            return Err(RuleRefusal::NoPremiumNearTarget);
        }
        let look_up = if p == target {
            true
        } else {
            match leg {
                OptionLeg::Ce => p > target,
                OptionLeg::Pe => p < target,
            }
        };
        let next = if look_up {
            ((at + 1)..self.rungs.len()).find(|&idx| self.rungs[idx].id(leg).is_some())
        } else {
            (0..at).rev().find(|&idx| self.rungs[idx].id(leg).is_some())
        };
        if let Some(n) = next
            && (!(lo..=hi).contains(&n) || price(n).is_none())
        {
            return Err(RuleRefusal::NearerStrikeUnpriced);
        }
        Ok(at)
    }
}

/// Every underlying's strike list for one trading day, by the underlying's own
/// spot key.
#[derive(Debug, Clone, Default)]
pub struct StrikeBook {
    limits: RuleLimits,
    ladders: HashMap<InstrumentKey, StrikeLadder>,
}

impl StrikeBook {
    #[must_use]
    pub fn new(limits: RuleLimits) -> Self {
        Self {
            limits,
            ladders: HashMap::new(),
        }
    }

    /// Files one list. Cold.
    pub fn insert(&mut self, underlying: InstrumentKey, ladder: StrikeLadder) {
        self.ladders.insert(underlying, ladder);
    }

    /// The list of one underlying. One hash probe, O(1).
    #[must_use]
    pub fn ladder(&self, underlying: &InstrumentKey) -> Option<&StrikeLadder> {
        self.ladders.get(underlying)
    }

    #[must_use]
    pub const fn limits(&self) -> RuleLimits {
        self.limits
    }

    #[must_use]
    pub fn underlyings(&self) -> usize {
        self.ladders.len()
    }
}
// O(1) EXEMPT: end

#[cfg(test)]
#[path = "strike_rule_tests.rs"]
mod tests;
