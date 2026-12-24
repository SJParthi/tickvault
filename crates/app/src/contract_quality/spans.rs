//! Stretches of one day as `(from, to)` IST seconds, `to` exclusive. Pure and
//! cold: each contract holds a handful, so every helper is O(n log n) in a
//! handful. A list is "tidy" when it is sorted, with no empty and no touching
//! or overlapping stretches; [`tidy`] makes one, and the other helpers take and
//! return tidy lists.

/// `(from, to)` IST seconds of the day, `to` exclusive.
pub type Span = (u32, u32);

/// Sorts, drops empty stretches and joins the ones that touch or overlap.
#[must_use]
pub fn tidy(mut spans: Vec<Span>) -> Vec<Span> {
    spans.retain(|(from, to)| from < to);
    spans.sort_unstable();
    let mut out: Vec<Span> = Vec::with_capacity(spans.len());
    for (from, to) in spans {
        match out.last_mut() {
            Some(last) if from <= last.1 => last.1 = last.1.max(to),
            _ => out.push((from, to)),
        }
    }
    out
}

/// The parts of `a` that no stretch of `b` covers.
#[must_use]
pub fn subtract(a: &[Span], b: &[Span]) -> Vec<Span> {
    let mut out = Vec::with_capacity(a.len());
    for &(from, to) in a {
        let mut at = from;
        for &(cut_from, cut_to) in b {
            if cut_to <= at || cut_from >= to {
                continue;
            }
            if cut_from > at {
                out.push((at, cut_from));
            }
            at = at.max(cut_to);
        }
        if at < to {
            out.push((at, to));
        }
    }
    out
}

/// The parts of `a` that `b` covers too.
#[must_use]
pub fn intersect(a: &[Span], b: &[Span]) -> Vec<Span> {
    let mut out = Vec::new();
    for &(from, to) in a {
        for &(other_from, other_to) in b {
            let both = (from.max(other_from), to.min(other_to));
            if both.0 < both.1 {
                out.push(both);
            }
        }
    }
    tidy(out)
}

/// Seconds covered by a tidy list.
#[must_use]
pub fn covered_secs(spans: &[Span]) -> u32 {
    spans
        .iter()
        .fold(0, |sum, (from, to)| sum.saturating_add(to - from))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn set(spans: &[Span]) -> [bool; 64] {
        let mut out = [false; 64];
        for &(from, to) in spans {
            for slot in out.iter_mut().take(to as usize).skip(from as usize) {
                *slot = true;
            }
        }
        out
    }

    fn some_spans() -> impl Strategy<Value = Vec<Span>> {
        proptest::collection::vec((0_u32..64, 0_u32..64), 0..8)
    }

    proptest! {
        /// Every helper agrees with the same question asked second by second.
        #[test]
        fn proptest_tidy_subtract_intersect_covered_secs_match_a_second_by_second_day(
            a in some_spans(), b in some_spans(),
        ) {
            let (ta, tb) = (tidy(a.clone()), tidy(b.clone()));
            let (sa, sb) = (set(&a), set(&b));
            prop_assert_eq!(set(&ta), sa);
            prop_assert!(ta.windows(2).all(|w| w[0].1 < w[1].0), "tidy leaves a real gap");
            prop_assert!(ta.iter().all(|s| s.0 < s.1));
            let minus = set(&subtract(&ta, &tb));
            let both = set(&intersect(&ta, &tb));
            prop_assert!((0..64).all(|i| minus[i] == (sa[i] && !sb[i])));
            prop_assert!((0..64).all(|i| both[i] == (sa[i] && sb[i])));
            prop_assert_eq!(
                covered_secs(&ta) as usize,
                sa.iter().filter(|x| **x).count()
            );
        }
    }
}
