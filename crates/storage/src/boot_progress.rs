//! Signs of life while the app starts (2026-12-24).
//!
//! systemd puts no limit on a start (`TimeoutStartSec=infinity`), because a
//! start that replays a large frame log is healthy and slow. So a start that
//! hung waited for a person. Each boot step, and each recorded segment the
//! replay reads, calls [`note`]; the app's `boot_deadline` thread restarts a
//! process whose count stopped moving before [`mark_ready`].
//!
//! Boot only: one relaxed add per step or per 128 MiB segment, never per
//! frame. O(1), no lock, no allocation.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

static STEPS: AtomicU64 = AtomicU64::new(0);
static READY: AtomicBool = AtomicBool::new(false);
static BOUNDED: AtomicU64 = AtomicU64::new(0);

/// One more boot step done, or one more healthy wait taken.
pub fn note() {
    STEPS.fetch_add(1, Ordering::Relaxed);
}

/// Steps noted so far by this process.
#[must_use]
pub fn count() -> u64 {
    STEPS.load(Ordering::Relaxed)
}

/// Held during a boot step made of many database statements that each have
/// their own time limit. A database that answers none of them makes such a
/// step long, not hung, so the deadline waits longer while one is held.
#[must_use]
pub struct BoundedStep(&'static AtomicU64);

impl BoundedStep {
    fn enter(held: &'static AtomicU64) -> Self {
        note();
        held.fetch_add(1, Ordering::AcqRel);
        Self(held)
    }
}

impl Drop for BoundedStep {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
        note();
    }
}

/// Start of such a step; it ends when the value is dropped.
pub fn bounded_step() -> BoundedStep {
    BoundedStep::enter(&BOUNDED)
}

/// Whether such a step is running.
#[must_use]
pub fn in_bounded_step() -> bool {
    BOUNDED.load(Ordering::Acquire) > 0
}

/// The start is over: the app has told systemd it is ready.
pub fn mark_ready() {
    READY.store(true, Ordering::Release);
}

/// Whether [`mark_ready`] was called.
#[must_use]
pub fn is_ready() -> bool {
    READY.load(Ordering::Acquire)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_bounded_step_is_held_until_dropped_and_in_bounded_step_sees_it() {
        static HELD: AtomicU64 = AtomicU64::new(0);
        let (one, two) = (BoundedStep::enter(&HELD), BoundedStep::enter(&HELD));
        assert_eq!(HELD.load(Ordering::Acquire), 2);
        drop(one);
        let before = count();
        drop(two);
        assert_eq!(HELD.load(Ordering::Acquire), 0);
        assert!(count() > before, "the end of a step is progress");
        let _step = bounded_step();
        assert!(in_bounded_step());
        assert!(
            include_str!("dhan_live_crossverify_persistence.rs")
                .split_once("pub async fn ensure_dhan_live_crossverify_tables(")
                .and_then(|(_, body)| body.split_once("for ddl in "))
                .is_some_and(|(head, _)| head.contains("= crate::boot_progress::bounded_step();"))
        );
    }

    /// The replay itself is checked too: a start that is busy reading
    /// recorded segments must never look hung.
    #[test]
    fn test_note_count_mark_ready_is_ready_and_the_replay_notes_each_segment() {
        let before = count();
        note();
        assert!(count() > before);
        mark_ready();
        assert!(is_ready());

        let replay = include_str!("ws_frame_spill.rs");
        let segments = replay
            .split_once("for (seg_idx, path) in segments.iter().enumerate() {")
            .expect("the replay's segment loop") // APPROVED: test
            .1;
        assert!(
            segments
                .trim_start()
                .starts_with("crate::boot_progress::note();"),
            "every segment the replay reads must count as progress"
        );
        assert!(
            include_str!("fresh_start_reset.rs")
                .split_once("async fn exec(")
                .is_some_and(|(_, body)| body
                    .split_once("\n}")
                    .is_some_and(|(body, _)| body.contains("crate::boot_progress::note();"))),
            "every statement of the first-start reset must count as progress"
        );
    }
}
