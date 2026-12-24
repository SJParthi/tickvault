//! `[strategy_books]`: a separate position book, score and stop for each paper
//! strategy, and the answer each strategy gets about its own orders.
//!
//! Absent section means OFF. PAPER ONLY: it changes what the paper chain
//! (`[live_fill]`) does and never sends anything to a broker.
//!
//! Every strategy that may open a trade is listed here by its recipe name,
//! with its own daily loss limit. A strategy with no entry, or with a limit of
//! 0, opens nothing: the limit is the owner's number and is never guessed.
//! Closing a trade is never refused by any of these values.

use anyhow::{Result, bail};
use serde::Deserialize;

/// The most strategies one paper chain runs at once. Each one adds one engine
/// call per tick of its own contracts, so the number is small and fixed.
pub const MAX_STRATEGIES: usize = 4;

/// `[strategy_books]`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct StrategyBooksConfig {
    /// Master switch. Default OFF.
    #[serde(default)]
    pub enabled: bool,
    /// One `[[strategy_books.strategy]]` per strategy, most important first.
    /// When two strategies ask in the same instant the earlier one is heard
    /// first. At most [`MAX_STRATEGIES`].
    #[serde(default)]
    pub strategy: Vec<StrategyBookEntry>,
}

/// One `[[strategy_books.strategy]]`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct StrategyBookEntry {
    /// The recipe's `name`, exactly.
    pub name: String,
    /// The day's loss, in rupees, at which this strategy stops opening trades
    /// until the next day. 0 (the default) means not decided: it opens none.
    #[serde(default)]
    pub daily_loss_limit_rupees: u32,
    /// The owner's own switch: `true` stops new trades from this strategy.
    #[serde(default)]
    pub entries_off: bool,
}

impl StrategyBooksConfig {
    /// The entry for recipe `name`, with its place in the list. O(listed),
    /// at most [`MAX_STRATEGIES`]; read at boot only.
    #[must_use]
    pub fn entry(&self, name: &str) -> Option<(usize, &StrategyBookEntry)> {
        self.strategy
            .iter()
            .enumerate()
            .find(|(_, e)| e.name == name)
    }

    /// Checked at boot whether or not the switch is on.
    ///
    /// # Errors
    /// More than [`MAX_STRATEGIES`] entries, an empty name, or a name twice.
    pub fn validate(&self) -> Result<()> {
        if self.strategy.len() > MAX_STRATEGIES {
            bail!(
                "strategy_books: {} strategies listed, at most {MAX_STRATEGIES}",
                self.strategy.len()
            );
        }
        for (i, e) in self.strategy.iter().enumerate() {
            if e.name.trim().is_empty() || e.name.trim() != e.name {
                bail!("strategy_books: strategy {i} has an empty or padded name");
            }
            if self.strategy.iter().take(i).any(|x| x.name == e.name) {
                bail!("strategy_books: strategy {:?} is listed twice", e.name);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str) -> StrategyBookEntry {
        StrategyBookEntry {
            name: name.to_owned(),
            daily_loss_limit_rupees: 0,
            entries_off: false,
        }
    }

    #[test]
    fn test_defaults_are_off_and_a_missing_limit_reads_zero() {
        let c: StrategyBooksConfig = toml::from_str("").expect("empty");
        assert_eq!(c, StrategyBooksConfig::default());
        assert!(!c.enabled);
        let c: StrategyBooksConfig =
            toml::from_str("enabled = true\n[[strategy]]\nname = \"a\"\n").expect("one");
        assert!(c.enabled);
        assert_eq!(c.strategy, vec![entry("a")]);
    }

    #[test]
    fn test_entry_finds_by_exact_name_and_keeps_the_order() {
        let c = StrategyBooksConfig {
            enabled: true,
            strategy: vec![entry("a"), entry("b")],
        };
        assert_eq!(c.entry("b").map(|(i, _)| i), Some(1));
        assert!(c.entry("B").is_none());
        assert!(c.entry("").is_none());
    }

    #[test]
    fn test_validate_refuses_too_many_empty_padded_and_repeated_names() {
        let ok = |s: Vec<StrategyBookEntry>| {
            StrategyBooksConfig {
                enabled: true,
                strategy: s,
            }
            .validate()
            .is_ok()
        };
        assert!(ok(vec![]));
        assert!(ok(vec![entry("a"), entry("b"), entry("c"), entry("d")]));
        assert!(!ok(["a", "b", "c", "d", "e"].map(entry).to_vec()));
        assert!(!ok(vec![entry("")]));
        assert!(!ok(vec![entry(" a")]));
        assert!(!ok(vec![entry("a"), entry("a")]));
    }
}
