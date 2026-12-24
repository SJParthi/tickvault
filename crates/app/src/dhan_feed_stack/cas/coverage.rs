//! What keeps the daily closing-auction receipt from saying `ok` too early
//! (audit 2026-12-24): how complete the subscription was across the window,
//! and whether the saved rows are really in the table yet. Cold: one step per
//! 15 s of one window a day, and one bounded wait after it.

use std::future::Future;
use std::time::Duration;

/// How long the overlay may be short, in total, before the day reads
/// `partial`. A normal reconnect replays it within this.
const OVERLAY_SHORT_ALLOWED_SECS: u64 = 60;
const OVERLAY_SHORT_ALLOWED: Duration = Duration::from_secs(OVERLAY_SHORT_ALLOWED_SECS);

/// How long to wait between two counts of the saved rows, and how many times.
/// The table applies its log after the write is acknowledged, so the first
/// count can be honestly low.
const DB_RECOUNT_PAUSE_SECS: u64 = 30;
pub(super) const DB_RECOUNT_PAUSE: Duration = Duration::from_secs(DB_RECOUNT_PAUSE_SECS);
pub(super) const DB_RECOUNT_MAX: u32 = 10;

/// How much of the asked-for overlay was live, and for how long it was not.
/// The default asked for nothing and judges nothing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct OverlayCoverage {
    /// Instruments in the last subscribe sent.
    pub(super) requested: usize,
    short: Duration,
}

impl OverlayCoverage {
    /// One look at the overlay, `since_last` after the one before. A
    /// subscribe that landed late counts too: that part of the window has no
    /// packets either.
    pub(super) fn observe(&mut self, live: usize, since_last: Duration) {
        if live < self.requested {
            self.short = self.short.saturating_add(since_last);
        }
    }

    /// Turns an `ok` into `partial` when the overlay was not complete. Any
    /// other verdict already says what is wrong and stands.
    pub(super) fn refine(
        self,
        verdict: (&'static str, &'static str),
        applied: usize,
    ) -> (&'static str, &'static str) {
        if verdict.0 != "ok" {
            verdict
        } else if applied < self.requested {
            ("partial", "subscribed_below_cohort")
        } else if self.short > OVERLAY_SHORT_ALLOWED {
            ("partial", "overlay_lost_mid_window")
        } else {
            verdict
        }
    }
}

/// Counts the day's saved rows until at least `expected` are there, or
/// `max_recounts` more counts were taken. Returns the last count read; a
/// failed count ends the wait with what was read before it (`None` for the
/// first). The caller stops it on shutdown.
pub(super) async fn count_until_landed<F, Fut>(
    expected: u64,
    pause: Duration,
    max_recounts: u32,
    mut count: F,
) -> Option<i64>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Option<i64>>,
{
    let mut last = count().await?;
    for _ in 0..max_recounts {
        if u64::try_from(last).unwrap_or(0) >= expected {
            break;
        }
        tokio::time::sleep(pause).await;
        let Some(rows) = count().await else {
            break;
        };
        last = rows;
    }
    Some(last)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    const OK: (&str, &str) = ("ok", "window_complete");

    /// Regression: an overlay lost for the rest of the auction, or applied
    /// for 100 of 400 instruments, still read `ok`.
    #[test]
    fn test_regression_refine_reports_an_incomplete_overlay() {
        let step = Duration::from_secs(15);
        let mut c = OverlayCoverage {
            requested: 400,
            ..OverlayCoverage::default()
        };
        assert_eq!(c.refine(OK, 400), OK);
        assert_eq!(c.refine(OK, 100), ("partial", "subscribed_below_cohort"));
        c.observe(400, Duration::from_secs(600));
        assert_eq!(c.refine(OK, 400), OK, "a complete overlay loses nothing");
        // A reconnect inside a minute, down to 0 or to a part, is normal.
        for live in [0, 100, 0, 0] {
            c.observe(live, step);
        }
        assert_eq!(c.refine(OK, 400), OK);
        c.observe(0, step);
        assert_eq!(c.refine(OK, 400), ("partial", "overlay_lost_mid_window"));
        // A worse verdict is never replaced, and an unasked day is not judged.
        let missing = ("db_missing", "zero_db_rows_after_encode");
        assert_eq!(c.refine(missing, 400), missing);
        assert_eq!(OverlayCoverage::default().refine(OK, 0), OK);
    }

    /// Runs `count_until_landed` over scripted counts; returns the answer and
    /// how many counts were taken.
    async fn counted(expected: u64, script: &[Option<i64>]) -> (Option<i64>, usize) {
        let left = RefCell::new(script.iter().copied());
        let taken = Cell::new(0);
        let got = count_until_landed(expected, Duration::ZERO, 3, || {
            taken.set(taken.get() + 1);
            let next = left.borrow_mut().next().flatten();
            async move { next }
        })
        .await;
        (got, taken.get())
    }

    #[tokio::test]
    async fn test_count_until_landed_waits_for_the_rows_but_not_for_ever() {
        assert_eq!(counted(10, &[Some(10)]).await, (Some(10), 1));
        assert_eq!(counted(0, &[Some(0)]).await, (Some(0), 1));
        assert_eq!(
            counted(10, &[Some(0), Some(4), Some(12)]).await,
            (Some(12), 3)
        );
        assert_eq!(counted(10, &[Some(1); 9]).await, (Some(1), 4), "bounded");
        assert_eq!(counted(10, &[None]).await, (None, 1));
        assert_eq!(counted(10, &[Some(7), None]).await, (Some(7), 2));
    }
}
