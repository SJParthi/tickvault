//! When an open PAPER position must get out: stop, target, trailing,
//! breakeven and time rules, stepped one traded second at a time.
//!
//! Pure: no clock, no channel, no order. [`ExitState::on_second`] takes one
//! final 1 s bar (high and low), [`ExitState::on_clock`] the newest second,
//! and each answers whether a rule fired.
//!
//! # Whose rules these are
//!
//! Not tickvault's (`brutex-strategy-host-2026-10-29.md`: tickvault holds no
//! strategy). The stop and target prices come from the approved engine's own
//! `OrderIntent`; every other rule comes from the approved recipe's
//! `settings.live_exits` list, which is part of the hash-checked `recipe.json`
//! ([`rules_from_settings`]). A recipe without that list has no trailing,
//! breakeven or time rule; an unknown rule name or field refuses the recipe.
//!
//! # Published behaviour matched (brutex `xrule.rs::scan_law`, `kern.rs`)
//!
//! * Traded prices only: a second with no trade can fire a time rule, never a
//!   price rule. Reaching a level is enough.
//! * A trail is tested against the level in force BEFORE the second, then the
//!   second raises the best price; a breakeven stop works from the NEXT traded
//!   second after the one that armed it.
//! * A price rule touched in second `s` sends from `s + 1`; a time rule due at
//!   `t` sends from `t`. The earliest send wins; on a tie the order is stop,
//!   timed stop, breakeven, trail (activation 0), trail (with activation),
//!   target, go-positive, time.
//!
//! Where it differs, on purpose and named:
//!
//! * The reference price is the average of the whole entry fill, rounded
//!   against the position. brutex moves it block by block while the entry is
//!   still filling and keeps the better of it and the first fill price; the
//!   chain works a fill out once and does not keep its pieces.
//! * A rule touched while the entry was still filling sends once the entry
//!   has ended (as brutex does), but is labelled by the earliest second, where
//!   brutex applies the tie order to all of them.
//! * A rule that would send in `[15:08:00, 15:10:00)` makes no order of its
//!   own in brutex's engine (`stage.rs`, S14) and waits for the 15:10
//!   square-off; here it is sent at once.
//!
//! # Complexity
//!
//! At most [`MAX_RULES_PER_POSITION`] rules, a few integer compares each per
//! traded second of the position: O(1), no allocation. Nothing here runs per
//! tick.

use serde::Deserialize;
use tickvault_trading::brutex_host::worst_fill::{BPS_DENOMINATOR, MAX_PRICE_PAISE};

/// Rules one recipe may list (brutex's menu uses at most 7 per setting).
pub const MAX_RULES_PER_RECIPE: usize = 8;
/// Rules one position carries: the recipe's plus the order's own stop and
/// target price.
pub const MAX_RULES_PER_POSITION: usize = MAX_RULES_PER_RECIPE + 2;
/// The key of the rule list inside the recipe's `settings`.
pub const RECIPE_EXITS_KEY: &str = "live_exits";
/// The longest `after_secs` a rule may carry: one day.
const MAX_AFTER_SECS: u32 = 86_400;

/// One exit rule. Distances and offsets are paise from the entry's reference
/// price; levels are absolute paise.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(tag = "rule", rename_all = "snake_case", deny_unknown_fields)]
pub enum ExitRule {
    /// The price moved this far against the position.
    Stop { distance_paise: i64 },
    /// The price reached this stop level.
    StopAt { level_paise: i64 },
    /// The price moved this far in the position's favour.
    Target { distance_paise: i64 },
    /// The price reached this target level.
    TargetAt { level_paise: i64 },
    /// Once the gain reached `activate_paise` (0 = at once), a stop this far
    /// behind the best price.
    Trail {
        activate_paise: i64,
        distance_paise: i64,
    },
    /// As `Trail`, the distance being this share of the best price, at least
    /// one paisa.
    TrailPct {
        activate_paise: i64,
        give_back_bps: u32,
    },
    /// Once the gain reached `activate_paise`, from the next traded second a
    /// stop `offset_paise` against the reference (negative locks a profit).
    Breakeven {
        activate_paise: i64,
        offset_paise: i64,
    },
    /// From this many seconds after the entry, a stop `offset_paise` against
    /// the reference.
    TimedStop { after_secs: u32, offset_paise: i64 },
    /// Out at this many seconds after the entry, unless the last traded
    /// second before it lay wholly in profit.
    GoPositive { after_secs: u32 },
    /// Out at this many seconds after the entry.
    TimeExit { after_secs: u32 },
}

impl ExitRule {
    /// The label written on the order rows.
    #[must_use]
    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::Stop { .. } | Self::StopAt { .. } => "stop",
            Self::Target { .. } | Self::TargetAt { .. } => "target",
            Self::Trail { .. } | Self::TrailPct { .. } => "trail",
            Self::Breakeven { .. } => "breakeven",
            Self::TimedStop { .. } => "timed_stop",
            Self::GoPositive { .. } => "go_positive",
            Self::TimeExit { .. } => "time",
        }
    }

    /// Whether the rule is a plain stop in force from the first second.
    #[must_use]
    pub(super) const fn is_stop(self) -> bool {
        matches!(self, Self::Stop { .. } | Self::StopAt { .. })
    }

    /// Tie order (module docs). Lower wins.
    const fn rank(self) -> u8 {
        match self {
            Self::Stop { .. } | Self::StopAt { .. } => 0,
            Self::TimedStop { .. } => 1,
            Self::Breakeven { .. } => 2,
            Self::Trail { activate_paise, .. } | Self::TrailPct { activate_paise, .. } => {
                if activate_paise == 0 {
                    3
                } else {
                    4
                }
            }
            Self::Target { .. } | Self::TargetAt { .. } => 5,
            Self::GoPositive { .. } => 6,
            Self::TimeExit { .. } => 7,
        }
    }

    /// Whether every number is usable.
    const fn valid(self) -> bool {
        const fn price(p: i64) -> bool {
            p > 0 && p <= MAX_PRICE_PAISE
        }
        const fn gain(p: i64) -> bool {
            p >= 0 && p <= MAX_PRICE_PAISE
        }
        const fn offset(p: i64) -> bool {
            p >= -MAX_PRICE_PAISE && p <= MAX_PRICE_PAISE
        }
        const fn after(s: u32) -> bool {
            s > 0 && s <= MAX_AFTER_SECS
        }
        match self {
            Self::Stop { distance_paise } | Self::Target { distance_paise } => {
                price(distance_paise)
            }
            Self::StopAt { level_paise } | Self::TargetAt { level_paise } => price(level_paise),
            Self::Trail {
                activate_paise,
                distance_paise,
            } => gain(activate_paise) && price(distance_paise),
            Self::TrailPct {
                activate_paise,
                give_back_bps,
            } => gain(activate_paise) && give_back_bps > 0 && give_back_bps < BPS_DENOMINATOR,
            Self::Breakeven {
                activate_paise,
                offset_paise,
            } => gain(activate_paise) && offset(offset_paise),
            Self::TimedStop {
                after_secs,
                offset_paise,
            } => after(after_secs) && offset(offset_paise),
            Self::GoPositive { after_secs } | Self::TimeExit { after_secs } => after(after_secs),
        }
    }
}

/// The recipe's exit rules, from `settings.live_exits`. Absent (or null) is an
/// empty list. Cold, once per day setup.
///
/// # Errors
/// The list is not one, is too long, names an unknown rule or field, or
/// carries an unusable number: the recipe must not run with a rule ignored.
pub fn rules_from_settings(settings: &serde_json::Value) -> Result<Vec<ExitRule>, String> {
    let Some(v) = settings.get(RECIPE_EXITS_KEY).filter(|v| !v.is_null()) else {
        return Ok(Vec::new());
    };
    let rules = Vec::<ExitRule>::deserialize(v)
        .map_err(|e| format!("settings.{RECIPE_EXITS_KEY} was not understood: {e}"))?;
    if rules.len() > MAX_RULES_PER_RECIPE {
        return Err(format!(
            "settings.{RECIPE_EXITS_KEY} lists {} rules, at most {MAX_RULES_PER_RECIPE}",
            rules.len()
        ));
    }
    if let Some(r) = rules.iter().find(|r| !r.valid()) {
        return Err(format!(
            "settings.{RECIPE_EXITS_KEY} has an unusable rule: {r:?}"
        ));
    }
    Ok(rules)
}

/// The stop and target prices one entry order carried, paise.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EntryLevels {
    pub stop_paise: Option<i64>,
    pub target_paise: Option<i64>,
}

/// A rule that fired.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fired {
    pub rule: ExitRule,
    /// The level reached; `None` for a rule that fires on the clock.
    pub level_paise: Option<i64>,
}

#[derive(Debug, Clone, Copy)]
struct RuleState {
    rule: ExitRule,
    /// Trail: the best price since it woke. Breakeven: set once armed.
    /// Go-positive: set once judged and passed.
    best: Option<i64>,
    /// Came with an entry order (replaced by a later entry's own level).
    from_order: bool,
}

/// An unused slot (never read: `len` bounds every walk).
const EMPTY_RULE: RuleState = RuleState {
    rule: ExitRule::TimeExit { after_secs: 0 },
    best: None,
    from_order: false,
};

/// The exit rules of one open position and what they remember.
#[derive(Debug, Clone, Copy)]
pub struct ExitState {
    long: bool,
    reference_paise: i64,
    /// The first second the entry could fill in, IST epoch seconds.
    entry_sec: i64,
    rules: [RuleState; MAX_RULES_PER_POSITION],
    len: usize,
    /// High and low of the newest traded second.
    last: Option<(i64, i64)>,
    /// The worst price traded since the entry.
    worst_paise: i64,
}

impl ExitState {
    /// The rules of a position just opened. O(rules), no allocation.
    #[must_use]
    pub(super) fn new(
        long: bool,
        reference_paise: i64,
        entry_sec: i64,
        recipe_rules: &[ExitRule],
        levels: EntryLevels,
    ) -> Self {
        let mut s = Self {
            long,
            reference_paise,
            entry_sec,
            rules: [EMPTY_RULE; MAX_RULES_PER_POSITION],
            len: 0,
            last: None,
            worst_paise: reference_paise,
        };
        for r in recipe_rules.iter().take(MAX_RULES_PER_RECIPE) {
            s.push(*r, false);
        }
        s.set_levels(levels);
        s
    }

    /// Whether the position is long.
    #[must_use]
    pub(super) const fn is_long(&self) -> bool {
        self.long
    }

    /// The entry's reference price, paise.
    #[must_use]
    pub(super) const fn reference_paise(&self) -> i64 {
        self.reference_paise
    }

    /// The worst price traded since the entry, paise.
    #[must_use]
    pub(super) const fn worst_paise(&self) -> i64 {
        self.worst_paise
    }

    /// Whether a plain stop watches the position. O(rules).
    #[must_use]
    pub(super) fn has_stop(&self) -> bool {
        self.rules[..self.len].iter().any(|r| r.rule.is_stop())
    }

    /// More of the same side was bought or sold: the reference becomes the
    /// weighted average (rounded against the position), and a stop or target
    /// price the new order carried replaces the old one. A trail keeps the
    /// best price it saw. O(rules).
    pub(super) fn add(&mut self, held: i64, added: i64, price_paise: i64, levels: EntryLevels) {
        let (h, a) = (i128::from(held.max(0)), i128::from(added.max(0)));
        let total = h + a;
        if total > 0 {
            let cost = h * i128::from(self.reference_paise) + a * i128::from(price_paise);
            let avg = if self.long {
                (cost + total - 1).div_euclid(total)
            } else {
                cost.div_euclid(total)
            };
            self.reference_paise = i64::try_from(avg).unwrap_or(self.reference_paise);
        }
        self.set_levels(levels);
    }

    /// Puts `rule` in tie order. A full table (never reachable: the recipe
    /// part and the order part are both bounded) leaves it out.
    fn push(&mut self, rule: ExitRule, from_order: bool) {
        if self.len >= MAX_RULES_PER_POSITION {
            return;
        }
        let mut at = self.len;
        while at > 0 && self.rules[at - 1].rule.rank() > rule.rank() {
            self.rules[at] = self.rules[at - 1];
            at -= 1;
        }
        self.rules[at] = RuleState {
            rule,
            best: None,
            from_order,
        };
        self.len += 1;
    }

    fn set_levels(&mut self, levels: EntryLevels) {
        if let Some(level_paise) = levels.stop_paise {
            self.drop_order_rule(true);
            self.push(ExitRule::StopAt { level_paise }, true);
        }
        if let Some(level_paise) = levels.target_paise {
            self.drop_order_rule(false);
            self.push(ExitRule::TargetAt { level_paise }, true);
        }
    }

    /// Removes the stop (or target) an earlier entry order carried.
    fn drop_order_rule(&mut self, stop: bool) {
        let found = self.rules[..self.len]
            .iter()
            .position(|r| r.from_order && r.rule.is_stop() == stop);
        if let Some(i) = found {
            self.rules.copy_within(i + 1..self.len, i);
            self.len -= 1;
        }
    }

    /// `price` is at or past `level` on the losing side.
    const fn against(&self, price: i64, level: i64) -> bool {
        if self.long {
            price <= level
        } else {
            price >= level
        }
    }

    /// `x` paise on the losing side of `from`.
    const fn behind(&self, from: i64, x: i64) -> i64 {
        if self.long {
            from.saturating_sub(x)
        } else {
            from.saturating_add(x)
        }
    }

    /// `x` paise on the winning side of `from`.
    const fn ahead(&self, from: i64, x: i64) -> i64 {
        if self.long {
            from.saturating_add(x)
        } else {
            from.saturating_sub(x)
        }
    }

    /// One final traded second. A time rule due at or before `sec` goes
    /// first (it sends before a price touched in `sec` could). O(rules).
    pub(super) fn on_second(&mut self, sec: i64, high_paise: i64, low_paise: i64) -> Option<Fired> {
        if let Some(f) = self.on_clock(sec) {
            return Some(f);
        }
        let (adverse, favourable) = if self.long {
            (low_paise, high_paise)
        } else {
            (high_paise, low_paise)
        };
        self.worst_paise = if self.long {
            self.worst_paise.min(low_paise)
        } else {
            self.worst_paise.max(high_paise)
        };
        self.last = Some((high_paise, low_paise));
        for i in 0..self.len {
            let r = self.rules[i];
            let level = match r.rule {
                ExitRule::Stop { distance_paise } => {
                    Some(self.behind(self.reference_paise, distance_paise))
                }
                ExitRule::StopAt { level_paise } => Some(level_paise),
                ExitRule::TimedStop {
                    after_secs,
                    offset_paise,
                } => (sec >= self.due(after_secs))
                    .then(|| self.behind(self.reference_paise, offset_paise)),
                ExitRule::Breakeven { offset_paise, .. } => r
                    .best
                    .map(|_| self.behind(self.reference_paise, offset_paise)),
                ExitRule::Trail { distance_paise, .. } => {
                    r.best.map(|b| self.behind(b, distance_paise))
                }
                ExitRule::TrailPct { give_back_bps, .. } => {
                    r.best.map(|b| self.behind(b, share_of(b, give_back_bps)))
                }
                ExitRule::Target { distance_paise } => {
                    let level = self.ahead(self.reference_paise, distance_paise);
                    if self.reached(favourable, level) {
                        return Some(fired(r.rule, level));
                    }
                    None
                }
                ExitRule::TargetAt { level_paise } => {
                    if self.reached(favourable, level_paise) {
                        return Some(fired(r.rule, level_paise));
                    }
                    None
                }
                ExitRule::GoPositive { .. } | ExitRule::TimeExit { .. } => None,
            };
            if let Some(level) = level
                && self.against(adverse, level)
            {
                return Some(fired(r.rule, level));
            }
            // The level in force before this second was not touched: now the
            // second may wake the rule or raise its best price.
            let (ExitRule::Trail { activate_paise, .. }
            | ExitRule::TrailPct { activate_paise, .. }
            | ExitRule::Breakeven { activate_paise, .. }) = r.rule
            else {
                continue;
            };
            let best = match r.best {
                Some(b) if self.long => Some(b.max(favourable)),
                Some(b) => Some(b.min(favourable)),
                None => self
                    .reached(favourable, self.ahead(self.reference_paise, activate_paise))
                    .then_some(favourable),
            };
            self.rules[i].best = best;
        }
        None
    }

    /// The time rules at second `sec`: fires the earliest one due at or
    /// before it (the tie order for equal seconds). Call it with every second
    /// in order. A go-positive rule is judged once, on the last second traded
    /// before it fell due. O(rules).
    pub(super) fn on_clock(&mut self, sec: i64) -> Option<Fired> {
        let in_profit = self.last_second_in_profit();
        let mut best: Option<(i64, ExitRule)> = None;
        for i in 0..self.len {
            let r = self.rules[i];
            let due = match r.rule {
                ExitRule::GoPositive { after_secs } | ExitRule::TimeExit { after_secs } => {
                    self.due(after_secs)
                }
                _ => continue,
            };
            if due > sec {
                continue;
            }
            if matches!(r.rule, ExitRule::GoPositive { .. }) {
                if r.best.is_some() {
                    continue;
                }
                if in_profit {
                    // Judged and passed: it never fires later.
                    self.rules[i].best = Some(due);
                    continue;
                }
            }
            if best.is_none_or(|(d, _)| due < d) {
                best = Some((due, r.rule));
            }
        }
        best.map(|(_, rule)| Fired {
            rule,
            level_paise: None,
        })
    }

    fn due(&self, after_secs: u32) -> i64 {
        self.entry_sec.saturating_add(i64::from(after_secs))
    }

    /// `price` is at or past `level` on the winning side.
    const fn reached(&self, price: i64, level: i64) -> bool {
        if self.long {
            price >= level
        } else {
            price <= level
        }
    }

    /// The newest traded second lay wholly on the winning side of the
    /// reference. `false` when nothing traded yet.
    fn last_second_in_profit(&self) -> bool {
        self.last.is_some_and(|(high, low)| {
            if self.long {
                low > self.reference_paise
            } else {
                high < self.reference_paise
            }
        })
    }
}

const fn fired(rule: ExitRule, level: i64) -> Fired {
    Fired {
        rule,
        level_paise: Some(level),
    }
}

/// `bps` of `price`, rounded down, at least one paisa. O(1).
fn share_of(price: i64, bps: u32) -> i64 {
    let d = i128::from(price.max(0)) * i128::from(bps) / i128::from(BPS_DENOMINATOR);
    i64::try_from(d).unwrap_or(i64::MAX).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const E0: i64 = 1_779_355_200;

    fn long(rules: &[ExitRule], levels: EntryLevels) -> ExitState {
        ExitState::new(true, 10_000, E0, rules, levels)
    }

    fn levels(stop: i64, target: i64) -> EntryLevels {
        EntryLevels {
            stop_paise: Some(stop),
            target_paise: Some(target),
        }
    }

    #[test]
    fn test_rules_from_settings_reads_every_rule_and_refuses_what_it_cannot_use() {
        let v = serde_json::json!({"live_exits": [
            {"rule": "stop", "distance_paise": 500},
            {"rule": "stop_at", "level_paise": 9500},
            {"rule": "target", "distance_paise": 900},
            {"rule": "target_at", "level_paise": 12000},
            {"rule": "trail", "activate_paise": 0, "distance_paise": 300},
            {"rule": "trail_pct", "activate_paise": 100, "give_back_bps": 1000},
            {"rule": "breakeven", "activate_paise": 400, "offset_paise": -50},
            {"rule": "time_exit", "after_secs": 1800}
        ], "other": 1});
        let r = rules_from_settings(&v).expect("rules");
        assert_eq!(r.len(), 8);
        assert_eq!(
            r[0],
            ExitRule::Stop {
                distance_paise: 500
            }
        );
        assert_eq!(r[7].label(), "time");
        for ok in [
            serde_json::json!({}),
            serde_json::json!(null),
            serde_json::json!({"live_exits": null}),
            serde_json::json!({"live_exits": []}),
        ] {
            assert_eq!(rules_from_settings(&ok), Ok(Vec::new()));
        }
        for bad in [
            serde_json::json!({"live_exits": {"rule": "stop", "distance_paise": 5}}),
            serde_json::json!({"live_exits": [{"rule": "magic"}]}),
            serde_json::json!({"live_exits": [{"rule": "stop"}]}),
            serde_json::json!({"live_exits": [{"rule": "stop", "distance_paise": 0}]}),
            serde_json::json!({"live_exits": [{"rule": "stop", "distance_paise": -5}]}),
            serde_json::json!({"live_exits": [{"rule": "stop", "distance_paise": 5, "extra": 1}]}),
            serde_json::json!({"live_exits": [{"rule": "trail_pct", "activate_paise": 0, "give_back_bps": 10000}]}),
            serde_json::json!({"live_exits": [{"rule": "time_exit", "after_secs": 0}]}),
            serde_json::json!({"live_exits": vec![serde_json::json!({"rule": "time_exit", "after_secs": 5}); 9]}),
        ] {
            assert!(rules_from_settings(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn test_on_second_stop_wins_when_stop_and_target_are_touched_together() {
        let mut s = long(&[], levels(9_500, 11_000));
        assert!(s.has_stop() && s.is_long());
        assert_eq!(s.on_second(E0, 10_100, 9_501), None);
        let f = s.on_second(E0 + 1, 11_500, 9_000).expect("fires");
        assert_eq!((f.rule.label(), f.level_paise), ("stop", Some(9_500)));
        assert!(f.rule.is_stop());
        assert_eq!(s.worst_paise(), 9_000);
        // Touching is enough, and the mirror for a sold position.
        let mut sold = ExitState::new(false, 10_000, E0, &[], levels(10_500, 9_000));
        assert_eq!(sold.on_second(E0, 10_499, 9_001), None);
        assert_eq!(
            sold.on_second(E0 + 1, 10_000, 9_000)
                .map(|f| f.rule.label()),
            Some("target")
        );
        assert_eq!(
            sold.on_second(E0 + 2, 10_500, 9_500)
                .map(|f| f.rule.label()),
            Some("stop")
        );
    }

    #[test]
    fn test_on_second_trail_tests_the_old_level_before_the_new_best() {
        let trail = ExitRule::Trail {
            activate_paise: 0,
            distance_paise: 100,
        };
        let mut s = long(&[trail], EntryLevels::default());
        assert_eq!(
            s.on_second(E0, 10_050, 9_000),
            None,
            "wakes, not tested yet"
        );
        // A new best 10,400 and a low 10,000 in one second: the level in
        // force was 9,950, so it does not fire.
        assert_eq!(s.on_second(E0 + 1, 10_400, 10_000), None);
        let f = s.on_second(E0 + 2, 10_350, 10_300).expect("fires");
        assert_eq!(f.level_paise, Some(10_300));
    }

    #[test]
    fn test_on_second_breakeven_arms_from_the_next_second_and_timed_stop_from_its_time() {
        let be = ExitRule::Breakeven {
            activate_paise: 200,
            offset_paise: 0,
        };
        let mut s = long(&[be], EntryLevels::default());
        assert_eq!(s.on_second(E0, 10_200, 9_900), None, "arms only");
        assert_eq!(
            s.on_second(E0 + 1, 10_100, 10_000).map(|f| f.rule.label()),
            Some("breakeven")
        );
        let ts = ExitRule::TimedStop {
            after_secs: 10,
            offset_paise: 50,
        };
        let mut s = long(&[ts], EntryLevels::default());
        assert_eq!(s.on_second(E0 + 9, 10_000, 9_000), None);
        assert_eq!(
            s.on_second(E0 + 10, 10_000, 9_950).map(|f| f.level_paise),
            Some(Some(9_950))
        );
    }

    #[test]
    fn test_on_clock_time_exit_and_go_positive_is_judged_once() {
        let time = ExitRule::TimeExit { after_secs: 30 };
        let mut s = long(&[time], levels(9_500, 20_000));
        assert_eq!(s.on_clock(E0 + 29), None);
        assert_eq!(s.on_clock(E0 + 30).map(|f| f.rule.label()), Some("time"));
        // A stop touched in the second before the time is due wins the tie.
        assert_eq!(
            s.on_second(E0 + 29, 10_000, 9_400).map(|f| f.rule.label()),
            Some("stop")
        );
        // One touched in the due second itself is later than the clock.
        assert_eq!(
            s.on_second(E0 + 30, 10_000, 9_400).map(|f| f.rule.label()),
            Some("time")
        );
        let go = ExitRule::GoPositive { after_secs: 5 };
        let mut s = long(&[go], EntryLevels::default());
        assert_eq!(s.on_second(E0 + 1, 10_300, 10_001), None);
        assert_eq!(s.on_clock(E0 + 5), None, "in profit: passed");
        assert_eq!(s.on_second(E0 + 6, 9_000, 8_000), None);
        assert_eq!(s.on_clock(E0 + 60), None, "never judged again");
        let mut s = long(&[go], EntryLevels::default());
        assert_eq!(
            s.on_clock(E0 + 5).map(|f| f.rule.label()),
            Some("go_positive"),
            "no trade is not a profit"
        );
    }

    #[test]
    fn test_add_averages_against_the_position_and_replaces_only_the_order_levels() {
        let trail = ExitRule::Trail {
            activate_paise: 0,
            distance_paise: 100,
        };
        let mut s = long(&[trail], levels(9_500, 12_000));
        assert_eq!(s.on_second(E0, 10_400, 10_390), None);
        s.add(
            10,
            20,
            10_001,
            EntryLevels {
                stop_paise: Some(9_800),
                target_paise: None,
            },
        );
        assert_eq!(s.reference_paise(), 10_001, "rounded up for a long");
        // The trail kept its best price (10,400): the level is 10,300.
        let mut t = s;
        assert_eq!(
            t.on_second(E0 + 1, 10_310, 10_300).map(|f| f.rule.label()),
            Some("trail")
        );
        assert_eq!(
            s.on_second(E0 + 1, 10_310, 9_790).map(|f| f.level_paise),
            Some(Some(9_800)),
            "the new stop, not the old one"
        );
        let mut sold = ExitState::new(false, 10_000, E0, &[], EntryLevels::default());
        sold.add(10, 20, 10_001, EntryLevels::default());
        assert_eq!(sold.reference_paise(), 10_000, "rounded down for a sale");
        assert!(!sold.has_stop() && !sold.is_long());
    }

    /// The published walk written out plainly, one rule at a time over the
    /// whole window: `(send second, level)`.
    fn reference_walk(
        rule: ExitRule,
        long: bool,
        r: i64,
        secs: &[(i64, i64, i64)],
        end: i64,
    ) -> Option<(i64, Option<i64>)> {
        let sign = if long { 1 } else { -1 };
        // Every price as a gain: positive is profit.
        let gain = |p: i64| sign * (p - r);
        let price = |g: i64| r + sign * g;
        let view: Vec<(i64, i64, i64)> = secs
            .iter()
            .map(|&(s, h, l)| (s, gain(h).max(gain(l)), gain(h).min(gain(l))))
            .collect();
        let timed = |at: i64| (at <= end).then_some((at, None));
        let trail = |act: i64, dist: &dyn Fn(i64) -> i64| {
            let mut best: Option<i64> = None;
            for &(s, up, down) in &view {
                if let Some(b) = best {
                    let level = b - dist(b);
                    if down <= level {
                        return Some((s + 1, Some(price(level))));
                    }
                }
                if best.is_some() || up >= act {
                    best = Some(best.map_or(up, |b| b.max(up)));
                }
            }
            None
        };
        match rule {
            ExitRule::Stop { distance_paise: x } => view
                .iter()
                .find(|v| v.2 <= -x)
                .map(|v| (v.0 + 1, Some(price(-x)))),
            ExitRule::StopAt { level_paise } => view
                .iter()
                .find(|v| v.2 <= gain(level_paise))
                .map(|v| (v.0 + 1, Some(level_paise))),
            ExitRule::Target { distance_paise: x } => view
                .iter()
                .find(|v| v.1 >= x)
                .map(|v| (v.0 + 1, Some(price(x)))),
            ExitRule::TargetAt { level_paise } => view
                .iter()
                .find(|v| v.1 >= gain(level_paise))
                .map(|v| (v.0 + 1, Some(level_paise))),
            ExitRule::Trail {
                activate_paise,
                distance_paise,
            } => trail(activate_paise, &|_| distance_paise),
            ExitRule::TrailPct {
                activate_paise,
                give_back_bps,
            } => trail(activate_paise, &|b| {
                (price(b) * i64::from(give_back_bps) / 10_000).max(1)
            }),
            ExitRule::Breakeven {
                activate_paise,
                offset_paise,
            } => {
                let armed = view.iter().position(|v| v.1 >= activate_paise)?;
                view[armed + 1..]
                    .iter()
                    .find(|v| v.2 <= -offset_paise)
                    .map(|v| (v.0 + 1, Some(price(-offset_paise))))
            }
            ExitRule::TimedStop {
                after_secs,
                offset_paise,
            } => view
                .iter()
                .filter(|v| v.0 >= E0 + i64::from(after_secs))
                .find(|v| v.2 <= -offset_paise)
                .map(|v| (v.0 + 1, Some(price(-offset_paise)))),
            ExitRule::TimeExit { after_secs } => timed(E0 + i64::from(after_secs)),
            ExitRule::GoPositive { after_secs } => {
                let at = E0 + i64::from(after_secs);
                let ok = view.iter().rfind(|v| v.0 < at).is_some_and(|v| v.2 > 0);
                if ok { None } else { timed(at) }
            }
        }
    }

    fn any_rule() -> impl Strategy<Value = ExitRule> {
        prop_oneof![
            (1i64..400).prop_map(|distance_paise| ExitRule::Stop { distance_paise }),
            (9_600i64..10_400).prop_map(|level_paise| ExitRule::StopAt { level_paise }),
            (1i64..400).prop_map(|distance_paise| ExitRule::Target { distance_paise }),
            (9_600i64..10_400).prop_map(|level_paise| ExitRule::TargetAt { level_paise }),
            (0i64..200, 1i64..300).prop_map(|(activate_paise, distance_paise)| ExitRule::Trail {
                activate_paise,
                distance_paise
            }),
            (0i64..200, 1u32..400).prop_map(|(activate_paise, give_back_bps)| {
                ExitRule::TrailPct {
                    activate_paise,
                    give_back_bps,
                }
            }),
            (0i64..200, -100i64..200).prop_map(|(activate_paise, offset_paise)| {
                ExitRule::Breakeven {
                    activate_paise,
                    offset_paise,
                }
            }),
            (1u32..60, -100i64..300).prop_map(|(after_secs, offset_paise)| ExitRule::TimedStop {
                after_secs,
                offset_paise
            }),
            (1u32..80).prop_map(|after_secs| ExitRule::GoPositive { after_secs }),
            (1u32..80).prop_map(|after_secs| ExitRule::TimeExit { after_secs }),
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(1_024))]

        /// The stepped rules equal the whole-window walk: same send second,
        /// same winner by the tie order, same level.
        #[test]
        fn proptest_on_second_and_on_clock_equal_the_whole_window_walk(
            is_long in any::<bool>(),
            rules in prop::collection::vec(any_rule(), 0..=MAX_RULES_PER_RECIPE),
            path in prop::collection::vec((any::<bool>(), 9_500i64..10_500, 0i64..200), 1..90),
        ) {
            let secs: Vec<(i64, i64, i64)> = path
                .iter()
                .enumerate()
                .filter(|(_, p)| p.0)
                .map(|(i, p)| (E0 + i64::try_from(i).unwrap_or(0), p.1 + p.2, p.1))
                .collect();
            let end = E0 + i64::try_from(path.len()).unwrap_or(0);
            let mut ranked = rules.clone();
            ranked.sort_by_key(|r| r.rank());
            let want = ranked
                .iter()
                .filter_map(|r| reference_walk(*r, is_long, 10_000, &secs, end).map(|h| (h, *r)))
                .min_by_key(|((at, _), _)| *at);
            let mut s = ExitState::new(is_long, 10_000, E0, &rules, EntryLevels::default());
            let mut got = None;
            for sec in E0..end {
                if let Some(&(_, h, l)) = secs.iter().find(|x| x.0 == sec)
                    && let Some(f) = s.on_second(sec, h, l)
                {
                    got = Some((sec + 1, f));
                    break;
                }
                if let Some(f) = s.on_clock(sec + 1) {
                    got = Some((sec + 1, f));
                    break;
                }
            }
            let want = want.map(|((at, level), rule)| (at, Fired { rule, level_paise: level }));
            prop_assert_eq!(got, want);
        }

        /// No price, distance or time can panic or wrap.
        #[test]
        fn proptest_on_second_never_panics_on_extreme_prices(
            is_long in any::<bool>(),
            r in 1i64..=MAX_PRICE_PAISE,
            x in 1i64..=MAX_PRICE_PAISE,
            path in prop::collection::vec((1i64..=MAX_PRICE_PAISE, 1i64..=MAX_PRICE_PAISE), 1..20),
        ) {
            let rules = [
                ExitRule::Stop { distance_paise: x },
                ExitRule::TrailPct { activate_paise: 0, give_back_bps: 9_999 },
                ExitRule::Target { distance_paise: x },
            ];
            let mut s = ExitState::new(is_long, r, E0, &rules, EntryLevels::default());
            for (i, (a, b)) in path.iter().enumerate() {
                let _ = s.on_second(E0 + i64::try_from(i).unwrap_or(0), *a.max(b), *a.min(b));
            }
            s.add(i64::MAX, i64::MAX, x, EntryLevels::default());
            prop_assert!(s.reference_paise() >= r.min(x) && s.reference_paise() <= r.max(x));
        }
    }
}
