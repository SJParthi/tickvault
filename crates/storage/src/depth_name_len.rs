//! The contract-name LENGTH of each instrument, remembered by the depth book
//! writer (24 December 2026 speed sweep).
//!
//! The frame drain stages a book row without its text; all it needs from the
//! contract name is the length, for the exact text size the flush trigger
//! reads. Until this module it asked the whole day's name table (90,810 names
//! that day) on almost every packet, because a live frame carries one
//! packet and the next frame is another instrument: one hash, the table's two
//! cache lines, then the name's own bytes, each a likely cache miss.
//!
//! This is one fixed, direct-mapped table. A slot holds the exact answer for
//! one `(security_id, segment)` under one publish generation of the name
//! table, so a publish makes every slot stale at once with nothing to clear.
//! Two instruments sharing a slot replace each other and are looked up again:
//! slower, never wrong. O(1), no allocation after construction; SPACE fixed at
//! [`NAME_LEN_SLOTS`] slots, only for a book writer.

use crate::depth_persistence::DepthLayout;

/// Slots of the table; a power of two, above the 25,000 instruments one
/// account may subscribe.
const NAME_LEN_SLOTS: usize = 32_768;

const _: () = assert!(NAME_LEN_SLOTS.is_power_of_two());

/// Never a settled generation (those are even), so an unused slot never
/// answers.
const EMPTY_GENERATION: u64 = 1;

#[derive(Clone, Copy, Debug)]
struct Slot {
    security_id: i64,
    segment: &'static str,
    generation: u64,
    name_len: Option<u16>,
}

const EMPTY_SLOT: Slot = Slot {
    security_id: 0,
    segment: "",
    generation: EMPTY_GENERATION,
    name_len: None,
};

/// See the module docs.
#[derive(Debug)]
pub(crate) struct NameLenCache {
    slots: Vec<Slot>,
}

impl NameLenCache {
    /// The table for a writer of `layout`: only a book writer looks lengths
    /// up, so a level writer's holds nothing. One allocation, cold.
    #[must_use]
    pub(crate) fn for_layout(layout: DepthLayout) -> Self {
        let slots = match layout {
            DepthLayout::Book => vec![EMPTY_SLOT; NAME_LEN_SLOTS],
            DepthLayout::Levels => Vec::new(),
        };
        Self { slots }
    }

    /// The escaped name length of `(security_id, segment)` in the name table
    /// of `generation`, which must be settled (even). `lookup` reads that
    /// table and runs only when no slot already holds the answer.
    #[inline]
    pub(crate) fn resolve(
        &mut self,
        security_id: i64,
        segment: &'static str,
        generation: u64,
        lookup: impl FnOnce() -> Option<usize>,
    ) -> Option<usize> {
        let slot = usize::try_from(security_id)
            .ok()
            .and_then(|id| self.slots.get_mut(id & (NAME_LEN_SLOTS - 1)));
        let Some(slot) = slot else {
            return lookup();
        };
        if slot.security_id == security_id
            && slot.generation == generation
            && slot.segment == segment
        {
            return slot.name_len.map(usize::from);
        }
        let name_len = lookup();
        // A length past `u16` is never published (64 characters at most); it
        // is simply not remembered.
        if let Ok(short) = name_len.map(u16::try_from).transpose() {
            *slot = Slot {
                security_id,
                segment,
                generation,
                name_len: short,
            };
        }
        name_len
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::cell::Cell;

    fn book() -> NameLenCache {
        NameLenCache::for_layout(DepthLayout::Book)
    }

    #[test]
    fn test_regression_a_repeated_instrument_is_looked_up_once_per_publish() {
        let mut cache = book();
        let lookups = Cell::new(0);
        let mut ask = |id, generation, answer| {
            cache.resolve(id, "NSE_FNO", generation, || {
                lookups.set(lookups.get() + 1);
                answer
            })
        };
        // Two instruments taking turns, as live one-packet frames do.
        for _ in 0..100 {
            assert_eq!(ask(50_001, 2, Some(28)), Some(28));
            assert_eq!(ask(50_002, 2, None), None, "no name is an answer too");
        }
        assert_eq!(ask(50_001, 4, Some(30)), Some(30), "a publish is seen");
        assert_eq!(lookups.get(), 3);
    }

    #[test]
    fn test_segments_and_slot_sharers_never_answer_for_each_other() {
        let mut cache = book();
        let far = 27 + i64::try_from(NAME_LEN_SLOTS).expect("fits");
        for _ in 0..3 {
            assert_eq!(cache.resolve(27, "IDX_I", 2, || Some(8)), Some(8));
            assert_eq!(cache.resolve(27, "NSE_EQ", 2, || Some(9)), Some(9));
            assert_eq!(cache.resolve(far, "IDX_I", 2, || Some(10)), Some(10));
        }
    }

    #[test]
    fn test_ids_and_lengths_it_cannot_hold_are_looked_up_every_time() {
        let mut cache = book();
        let mut levels = NameLenCache::for_layout(DepthLayout::Levels);
        for len in [Some(1), Some(2)] {
            assert_eq!(cache.resolve(-1, "NSE_FNO", 2, || len), len);
            assert_eq!(levels.resolve(5, "NSE_FNO", 2, || len), len);
        }
        assert_eq!(
            cache.resolve(6, "NSE_FNO", 2, || Some(70_000)),
            Some(70_000)
        );
        assert_eq!(cache.resolve(6, "NSE_FNO", 2, || Some(3)), Some(3));
    }

    proptest! {
        /// Always the answer a direct look at the table of that generation
        /// gives, whatever the order of instruments, segments and publishes.
        #[test]
        fn proptest_resolve_equals_the_direct_lookup(
            steps in prop::collection::vec((0_i64..6, any::<bool>(), any::<bool>(), 0_u64..3), 1..300),
        ) {
            let mut cache = book();
            let slots = i64::try_from(NAME_LEN_SLOTS).expect("fits");
            let mut generation = 0_u64;
            for (n, sharer, option, publishes) in steps {
                generation += 2 * publishes;
                let id = if sharer { n + slots } else { n };
                let segment = if option { "NSE_FNO" } else { "NSE_EQ" };
                let direct = || {
                    let mix = id.unsigned_abs() * 31 + generation * 7 + u64::from(option);
                    (!mix.is_multiple_of(5)).then(|| usize::try_from(mix % 128).unwrap_or(0))
                };
                prop_assert_eq!(cache.resolve(id, segment, generation, direct), direct());
            }
        }
    }
}
