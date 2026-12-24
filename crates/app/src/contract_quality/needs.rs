//! Is every instrument the strategy needs really arriving?
//!
//! The paper chain registers its strategy's universe when it starts. Before
//! the open and through the session the job in [`super::live`] asks how many of
//! them are on a socket that is delivering, names the ones that are not, and
//! publishes yes or no for the entry gate. An open paper position is always in
//! an instrument of this list, so a missing one of those is named here too. It
//! only reports: nothing is subscribed, and no exit waits for it.

use std::sync::{Arc, Mutex, PoisonError};

use tickvault_trading::brutex_host::InstrumentKey;

use super::ContractKey;

/// One strategy's instruments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Needed {
    /// Strategy name.
    pub strategy: String,
    /// Its approved version.
    pub version: u32,
    /// The instruments, sorted, once each.
    pub keys: Vec<ContractKey>,
    /// Those of [`Self::keys`] that are only still held from an earlier run
    /// and are not in the strategy's own list, sorted. A missing one is named,
    /// but it takes no entry, so it never counts against new entries.
    pub held_only: Vec<ContractKey>,
}

static NEEDED: Mutex<Option<Arc<Needed>>> = Mutex::new(None);

/// A strategy's instruments as the checks read them: its first `own` are its
/// own list, the rest are only held. Pure.
fn needed_from(strategy: &str, version: u32, universe: &[InstrumentKey], own: usize) -> Needed {
    let sorted = |list: &[InstrumentKey]| {
        let mut keys: Vec<ContractKey> = list
            .iter()
            .map(|k| (k.security_id, k.exchange_segment))
            .collect();
        keys.sort_unstable();
        keys.dedup();
        keys
    };
    let (mine, held) = universe.split_at(own.min(universe.len()));
    let mine = sorted(mine);
    let mut held_only = sorted(held);
    held_only.retain(|k| mine.binary_search(k).is_err());
    Needed {
        strategy: strategy.to_owned(),
        version,
        keys: sorted(universe),
        held_only,
    }
}

/// Registers the running strategy's instruments: the first `own` are its own
/// list, the rest are only held from before a restart. Called once, by the
/// start of the paper chain.
pub fn register_needed(strategy: &str, version: u32, universe: &[InstrumentKey], own: usize) {
    let needed = needed_from(strategy, version, universe, own);
    *NEEDED.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(needed));
}

/// The registered instruments, `None` while no strategy runs.
#[must_use]
pub fn needed_now() -> Option<Arc<Needed>> {
    NEEDED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

/// How many of a strategy's instruments are arriving.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NeedCheck {
    /// Instruments the strategy needs.
    pub needed: usize,
    /// Those arriving.
    pub live: usize,
    /// The rest, in key order.
    pub missing: Vec<ContractKey>,
}

impl NeedCheck {
    /// Whether at least `min_pct` percent are arriving. Rounded against the
    /// entry: 99 of 100 is not 100%. No instrument at all is never enough.
    #[must_use]
    pub fn enough(&self, min_pct: u32) -> bool {
        self.needed > 0 && (self.live as u128) * 100 >= (self.needed as u128) * u128::from(min_pct)
    }

    /// This check without `others` (sorted keys it was asked about). Pure,
    /// O(missing log others).
    #[must_use]
    pub fn without(&self, others: &[ContractKey]) -> Self {
        let missing: Vec<ContractKey> = self
            .missing
            .iter()
            .copied()
            .filter(|k| others.binary_search(k).is_err())
            .collect();
        let needed = self.needed.saturating_sub(others.len());
        Self {
            needed,
            live: needed.saturating_sub(missing.len()),
            missing,
        }
    }
}

/// Asks `is_live` about every key. Pure, O(keys).
#[must_use]
pub fn check_needed(keys: &[ContractKey], is_live: impl Fn(ContractKey) -> bool) -> NeedCheck {
    let missing: Vec<ContractKey> = keys.iter().copied().filter(|k| !is_live(*k)).collect();
    NeedCheck {
        needed: keys.len(),
        live: keys.len() - missing.len(),
        missing,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn test_register_needed_and_needed_now_keep_each_instrument_once_by_segment() {
        let key = |security_id, exchange_segment| InstrumentKey {
            security_id,
            exchange_segment,
        };
        let universe = [key(27, 2), key(27, 0), key(27, 2)];
        let needed = needed_from("demo", 3, &universe, universe.len());
        assert_eq!(needed.keys, [(27, 0), (27, 2)]);
        assert!(needed.held_only.is_empty());
        // Only what the strategy's own list does not hold is "only held".
        let needed = needed_from("demo", 3, &universe, 1);
        assert_eq!(needed.keys, [(27, 0), (27, 2)]);
        assert_eq!(needed.held_only, [(27, 0)]);
        assert_eq!((needed.strategy.as_str(), needed.version), ("demo", 3));
        // Another test may register its own strategy in between.
        register_needed("demo", 3, &universe, universe.len());
        assert!(needed_now().is_some());
    }

    #[test]
    fn test_check_needed_names_the_missing_and_enough_rounds_against_the_entry() {
        let keys: Vec<ContractKey> = (0..100).map(|i| (i, 2)).collect();
        let c = check_needed(&keys, |k| k.0 != 7);
        assert_eq!(
            (c.needed, c.live, c.missing.clone()),
            (100, 99, vec![(7, 2)])
        );
        assert!(!c.enough(100) && c.enough(99) && c.enough(1));
        assert!(
            !check_needed(&[], |_| true).enough(1),
            "no list is not enough"
        );
    }

    proptest! {
        #[test]
        fn proptest_enough_matches_the_exact_share(needed in 1_usize..500, live in 0_usize..500,
            pct in 1_u32..=100) {
            let live = live.min(needed);
            let c = NeedCheck { needed, live, missing: Vec::new() };
            let share = live as f64 * 100.0 / needed as f64;
            if (share - f64::from(pct)).abs() > 1e-6 {
                prop_assert_eq!(c.enough(pct), share > f64::from(pct));
            } else {
                prop_assert!(c.enough(pct));
            }
        }
    }
}
