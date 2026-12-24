//! The green light of the paper chain: may this instrument open a NEW trade
//! as far as the strategy's memory goes?
//!
//! Two switches, both off by default, and neither ever blocks an exit:
//!
//! * `[live_fill] require_warm_history`: an entry needs the stored history
//!   fed before 09:00 (`warm_start`) AND the engine's own ready answer for
//!   every timeframe of that instrument. Otherwise it is refused `not_warm`.
//! * `[live_fill] refuse_dirty_indicator_state`: once a candle built from
//!   missing or late ticks reached the engine, its averages and day levels
//!   stay wrong however clean the later candles look. New entries are refused
//!   `indicator_state_dirty` for the rest of the day: on one instrument after
//!   a late price or a partial first candle, on all of them after a stretch
//!   the whole feed lost (or a start after 09:15). Nothing rebuilds the
//!   engine's state during the day, so the mark is never taken back.
//!
//! O(1) per call, no allocation after construction, no lock.

/// Refusal reason: the instrument's history or readings are not ready.
pub const REASON_NOT_WARM: &str = "not_warm";
/// Refusal reason: a damaged candle reached the engine today.
pub const REASON_STATE_DIRTY: &str = "indicator_state_dirty";

/// See the module docs. [`WarmGate::off`] refuses nothing.
#[derive(Debug, Default)]
pub struct WarmGate {
    require_warm: bool,
    refuse_dirty: bool,
    /// Timeframes that receive live candles.
    fed_tfs: usize,
    /// Timeframes in the recipe (the stride of `ready`).
    tfs: usize,
    history_ok: Vec<bool>,
    /// `key * tfs + tf`.
    ready: Vec<bool>,
    ready_tfs: Vec<usize>,
    /// Instruments whose light is green.
    green: u32,
    dirty: Vec<bool>,
    all_dirty: bool,
}

impl WarmGate {
    /// Refuses nothing and keeps nothing.
    #[must_use]
    pub fn off() -> Self {
        Self::default()
    }

    /// All lights red. Cold; the only allocation.
    #[must_use]
    pub fn new(
        keys: usize,
        tfs: usize,
        fed_tfs: usize,
        require_warm: bool,
        refuse_dirty: bool,
    ) -> Self {
        Self {
            require_warm,
            refuse_dirty,
            fed_tfs,
            tfs,
            history_ok: vec![false; keys],
            ready: vec![false; keys.saturating_mul(tfs)],
            ready_tfs: vec![0; keys],
            green: 0,
            dirty: vec![false; keys],
            all_dirty: false,
        }
    }

    /// The two switches, `(require_warm, refuse_dirty)`.
    #[must_use]
    pub fn switches(&self) -> (bool, bool) {
        (self.require_warm, self.refuse_dirty)
    }

    /// Whether either switch is on. O(1).
    #[inline]
    #[must_use]
    pub fn active(&self) -> bool {
        self.require_warm || self.refuse_dirty
    }

    /// Whether an entry needs a green light. O(1).
    #[inline]
    #[must_use]
    pub fn requires_warm(&self) -> bool {
        self.require_warm
    }

    /// Every light red and every mark cleared: the engine was configured
    /// again, which wipes its memory. O(instruments × timeframes), cold.
    pub fn reset(&mut self) {
        self.history_ok.iter_mut().for_each(|h| *h = false);
        self.ready.iter_mut().for_each(|r| *r = false);
        self.ready_tfs.iter_mut().for_each(|n| *n = 0);
        self.green = 0;
        self.dirty.iter_mut().for_each(|d| *d = false);
        self.all_dirty = false;
    }

    fn is_green(&self, ki: usize) -> bool {
        self.history_ok.get(ki).copied().unwrap_or(false)
            && self
                .ready_tfs
                .get(ki)
                .is_some_and(|n| *n >= self.fed_tfs && self.fed_tfs > 0)
    }

    fn recount(&mut self, ki: usize, before: bool) {
        match (before, self.is_green(ki)) {
            (false, true) => self.green = self.green.saturating_add(1),
            (true, false) => self.green = self.green.saturating_sub(1),
            _ => {}
        }
    }

    /// Whether instrument `ki`'s stored history was fed whole. O(1).
    pub fn set_history(&mut self, ki: usize, ok: bool) {
        let before = self.is_green(ki);
        if let Some(h) = self.history_ok.get_mut(ki) {
            *h = ok;
        }
        self.recount(ki, before);
    }

    /// The engine's ready answer for `(ki, tf)`, asked after each closed
    /// candle. It may go back to not ready. O(1).
    #[inline]
    pub fn note_ready(&mut self, ki: usize, tf: usize, ready: bool) {
        if tf >= self.tfs {
            return;
        }
        let Some(slot) = self.ready.get_mut(ki * self.tfs + tf) else {
            return;
        };
        if *slot == ready {
            return;
        }
        *slot = ready;
        let before = self.is_green(ki);
        if let Some(n) = self.ready_tfs.get_mut(ki) {
            *n = if ready {
                n.saturating_add(1)
            } else {
                n.saturating_sub(1)
            };
        }
        self.recount(ki, before);
    }

    /// A damaged candle of instrument `ki` reached (or will reach) the
    /// engine. O(1).
    #[inline]
    pub fn mark_dirty(&mut self, ki: usize) {
        if let Some(d) = self.dirty.get_mut(ki) {
            *d = true;
        }
    }

    /// The feed lost a stretch of today's session: every instrument. O(1).
    #[inline]
    pub fn mark_all_dirty(&mut self) {
        self.all_dirty = self.refuse_dirty;
    }

    /// Why a NEW entry on instrument `ki` is refused, or `None`. The caller
    /// never asks for an exit. O(1): at most four array reads.
    #[inline]
    #[must_use]
    pub fn entry_refusal(&self, ki: usize) -> Option<&'static str> {
        if self.require_warm && !self.is_green(ki) {
            return Some(REASON_NOT_WARM);
        }
        if self.refuse_dirty && (self.all_dirty || self.dirty.get(ki).copied().unwrap_or(true)) {
            return Some(REASON_STATE_DIRTY);
        }
        None
    }

    /// `(ready, total)` instruments, or `None` when no light is required.
    /// O(1).
    #[must_use]
    pub fn counts(&self) -> Option<(u32, u32)> {
        self.require_warm.then(|| {
            (
                self.green,
                u32::try_from(self.history_ok.len()).unwrap_or(u32::MAX),
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn test_off_is_not_active_requires_warm_is_false_and_switches_and_counts_are_empty() {
        let mut g = WarmGate::off();
        g.mark_all_dirty();
        g.mark_dirty(0);
        g.note_ready(0, 0, true);
        g.set_history(0, true);
        g.reset();
        assert!(!g.active() && !g.requires_warm());
        assert_eq!(g.switches(), (false, false));
        assert_eq!(g.entry_refusal(0), None);
        assert_eq!(g.counts(), None);
    }

    #[test]
    fn test_entry_refusal_needs_set_history_and_note_ready_on_every_timeframe() {
        let mut g = WarmGate::new(2, 2, 2, true, false);
        assert_eq!(g.entry_refusal(0), Some(REASON_NOT_WARM));
        g.note_ready(0, 0, true);
        g.note_ready(0, 1, true);
        assert_eq!(g.entry_refusal(0), Some(REASON_NOT_WARM), "no history");
        g.set_history(0, true);
        assert_eq!(g.entry_refusal(0), None);
        assert_eq!(g.entry_refusal(1), Some(REASON_NOT_WARM), "its own light");
        assert_eq!(g.counts(), Some((1, 2)));
        // The engine may take the answer back.
        g.note_ready(0, 1, false);
        assert_eq!(g.entry_refusal(0), Some(REASON_NOT_WARM));
        assert_eq!(g.counts(), Some((0, 2)));
        // Outside the list: refused, never a guess.
        assert_eq!(g.entry_refusal(9), Some(REASON_NOT_WARM));
        g.reset();
        assert_eq!(g.counts(), Some((0, 2)));
    }

    #[test]
    fn test_mark_dirty_is_per_instrument_and_mark_all_dirty_is_not() {
        let mut g = WarmGate::new(2, 1, 1, false, true);
        assert_eq!(g.entry_refusal(0), None, "warmth is not required here");
        g.mark_dirty(0);
        assert_eq!(g.entry_refusal(0), Some(REASON_STATE_DIRTY));
        assert_eq!(g.entry_refusal(1), None);
        g.mark_all_dirty();
        assert_eq!(g.entry_refusal(1), Some(REASON_STATE_DIRTY));
        g.reset();
        assert_eq!(g.entry_refusal(1), None);
    }

    proptest! {
        /// The running count and every answer equal a plain recomputation.
        #[test]
        fn proptest_counts_and_entry_refusal_match_a_plain_model(
            ops in proptest::collection::vec((0usize..4, 0usize..4, any::<bool>(), 0u8..3), 0..200)
        ) {
            const KEYS: usize = 3;
            const TFS: usize = 3;
            let mut g = WarmGate::new(KEYS, TFS, TFS, true, true);
            let mut hist = [false; KEYS];
            let mut ready = [[false; TFS]; KEYS];
            let mut dirty = [false; KEYS];
            for (ki, tf, on, op) in ops {
                match op {
                    0 => { g.set_history(ki, on); if ki < KEYS { hist[ki] = on; } }
                    1 => { g.note_ready(ki, tf, on); if ki < KEYS && tf < TFS { ready[ki][tf] = on; } }
                    _ => { g.mark_dirty(ki); if ki < KEYS { dirty[ki] = true; } }
                }
                let green = |k: usize| hist[k] && ready[k].iter().all(|r| *r);
                let n = (0..KEYS).filter(|k| green(*k)).count();
                prop_assert_eq!(g.counts(), Some((u32::try_from(n).unwrap(), 3)));
                for (k, bad) in dirty.iter().enumerate() {
                    let want = if !green(k) { Some(REASON_NOT_WARM) }
                        else if *bad { Some(REASON_STATE_DIRTY) } else { None };
                    prop_assert_eq!(g.entry_refusal(k), want);
                }
            }
        }
    }
}
