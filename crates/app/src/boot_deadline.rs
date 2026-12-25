//! Restart a start that hangs (2026-12-24).
//!
//! The unit is `Type=notify` with `TimeoutStartSec=infinity`, so systemd never
//! ends a start, and its watchdog counts only once the app is ready. The
//! autopilot leaves a unit that is `activating` alone. A start that hung
//! therefore stayed down until a person came. A plain thread now ends the
//! process when the start made no progress for [`NO_PROGRESS_LIMIT`];
//! `Restart=always` starts it again.
//!
//! Progress is `boot_progress::note`: a boot step, a recorded segment read by
//! the replay, a poll of the wait for today's instrument list. A long replay
//! that still moves is never ended, however long it takes. A step made of many
//! database statements that each time out by themselves gets
//! [`BOUNDED_STEP_LIMIT`]: with a database that answers nothing one pass over
//! the tables takes half an hour, and a restart would only begin it again.
//!
//! Honest limits: only under systemd (elsewhere nothing would start the app
//! again); the thread starts after the one-shot subcommands, so a hang in
//! `main` before that is not covered; a wait inside the kernel that cannot be
//! interrupted also holds the exit. One restart per 15 minutes stays under the
//! unit's limit of five an hour, so a start that always hangs is retried and
//! the existing boot-heartbeat alarm still tells a person.

use std::sync::mpsc;
use std::time::{Duration, Instant};

use tickvault_common::error_code::ErrorCode;
use tickvault_storage::boot_progress;

/// Far above the longest healthy step: the notifier's strict
/// start (180 s) runs beside a compose start of at most 120 s and a wait of
/// at most 90 s for Docker, and a 512 MiB replay reads a segment in seconds.
const NO_PROGRESS_LIMIT: Duration = Duration::from_secs(900); // APPROVED: this IS the named constant
/// Above one pass of the longest such step, with every statement timing out:
/// the old-table sweep, under 200 statements of 10 s.
const BOUNDED_STEP_LIMIT: Duration = Duration::from_secs(7_200); // APPROVED: this IS the named constant
const POLL: Duration = Duration::from_secs(15); // APPROVED: this IS the named constant
/// How long the reason and the queued frames may take before the exit.
const LAST_WORDS_BUDGET: Duration = Duration::from_secs(8); // APPROVED: this IS the named constant
/// `source` of the line written before the exit.
const SOURCE: &str = "boot_no_progress";

/// What one look at the start says.
#[derive(Debug, PartialEq, Eq)]
enum Look {
    Moving,
    Ready,
    Hung,
}

/// The count last seen, and when it last moved.
struct Deadline {
    seen: u64,
    moved_at: Duration,
}

impl Deadline {
    /// `now` is time since any fixed start.
    fn look(&mut self, now: Duration, progress: u64, ready: bool, limit: Duration) -> Look {
        if ready {
            return Look::Ready;
        }
        if progress != self.seen {
            self.seen = progress;
            self.moved_at = now;
        }
        if now.saturating_sub(self.moved_at) >= limit {
            return Look::Hung;
        }
        Look::Moving
    }
}

/// Looks until the start is over. `true` when it hung.
fn hangs(
    mut now: impl FnMut() -> Duration,
    mut pause: impl FnMut(),
    progress: impl Fn() -> u64,
    ready: impl Fn() -> bool,
    in_bounded_step: impl Fn() -> bool,
) -> bool {
    let mut deadline = Deadline {
        seen: progress(),
        moved_at: now(),
    };
    loop {
        let limit = if in_bounded_step() {
            BOUNDED_STEP_LIMIT
        } else {
            NO_PROGRESS_LIMIT
        };
        match deadline.look(now(), progress(), ready(), limit) {
            Look::Moving => pause(),
            Look::Ready => return false,
            Look::Hung => return true,
        }
    }
}

/// Watches this start from its own OS thread. Does nothing outside systemd.
pub fn start() {
    if std::env::var_os("NOTIFY_SOCKET").is_none_or(|socket| socket.is_empty()) {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("tv-boot-deadline".to_string())
        .spawn(|| {
            let began = Instant::now();
            let hung = hangs(
                || began.elapsed(),
                || std::thread::sleep(POLL),
                boot_progress::count,
                boot_progress::is_ready,
                boot_progress::in_bounded_step,
            );
            if hung {
                end_the_process();
            }
        });
    if let Err(err) = spawned {
        crate::boot_fatal::record_fatal_boot_error(
            ErrorCode::Proc03Panicked,
            "boot_deadline_not_started",
            "the thread that restarts a hung start did not start; the start goes on without it",
            &err.to_string(),
        );
    }
}

/// Says why, lets the frame log write what it holds, then exits. The disk may
/// be what hung, so both run on a second thread and are waited for only
/// [`LAST_WORDS_BUDGET`].
fn end_the_process() {
    let (done, finished) = mpsc::sync_channel::<()>(1);
    let _last_words = std::thread::Builder::new()
        .name("tv-boot-last-words".to_string())
        .spawn(move || {
            let _outcome = tickvault_storage::ws_frame_spill::drain_registered_for_abort(
                tickvault_storage::ws_frame_spill::WAL_ABORT_DRAIN_BUDGET,
            );
            crate::boot_fatal::record_fatal_boot_error(
                ErrorCode::Proc03Panicked,
                SOURCE,
                "the start stopped making progress (not a panic); the app ends itself \
                 so that systemd starts it again",
                &format!("steps_done={}", boot_progress::count()),
            );
            let _told = done.send(());
        });
    let _finished = finished.recv_timeout(LAST_WORDS_BUDGET);
    std::process::exit(1);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    /// Runs `hangs` on a clock that only `pause` moves, one [`POLL`] at a
    /// time. Returns the answer and the time it took.
    fn run(progress: impl Fn(Duration) -> u64, ready: impl Fn(Duration) -> bool) -> (bool, u64) {
        run_with(progress, ready, |_| false)
    }

    fn run_with(
        progress: impl Fn(Duration) -> u64,
        ready: impl Fn(Duration) -> bool,
        bounded: impl Fn(Duration) -> bool,
    ) -> (bool, u64) {
        let clock = Cell::new(Duration::ZERO);
        let hung = hangs(
            || clock.get(),
            || clock.set(clock.get() + POLL),
            || progress(clock.get()),
            || ready(clock.get()),
            || bounded(clock.get()),
        );
        (hung, clock.get().as_secs())
    }

    #[test]
    fn test_a_start_that_stops_moving_is_ended_after_fifteen_minutes() {
        assert_eq!(run(|_| 7, |_| false), (true, 900));
        // It moved until minute 40 and then stopped.
        let stops = |now: Duration| now.as_secs().min(2_400) / 60;
        assert_eq!(run(stops, |_| false), (true, 2_400 + 900));
    }

    #[test]
    fn test_a_slow_replay_that_still_moves_is_never_ended() {
        // One segment every 14 minutes for ten hours.
        let slow = |now: Duration| now.as_secs() / 840;
        assert_eq!(run(slow, |now| now.as_secs() >= 36_000), (false, 36_000));
        // The last look before the limit still counts as moving.
        let barely = |now: Duration| now.as_secs() / 885;
        assert_eq!(run(barely, |now| now.as_secs() >= 36_000), (false, 36_000));
    }

    /// The database answers `SELECT 1` and then nothing: one pass over the
    /// tables is half an hour of statements that time out one by one.
    #[test]
    fn test_regression_a_database_that_hangs_on_every_statement_is_not_a_hung_start() {
        let pass = |now: Duration| now.as_secs() / 2_000;
        let done = |now: Duration| now.as_secs() >= 12_000;
        assert_eq!(run_with(pass, done, |_| true), (false, 12_000));
        // Such a step has an end too, and after it the short limit counts.
        assert_eq!(run_with(|_| 7, |_| false, |_| true), (true, 7_200));
        let first_half_hour = |now: Duration| now.as_secs() < 1_800;
        assert_eq!(
            run_with(
                |now| u64::from(!first_half_hour(now)),
                |_| false,
                first_half_hour
            ),
            (true, 1_800 + 900)
        );
    }

    #[test]
    fn test_a_ready_app_is_never_ended_whatever_the_count_does() {
        assert_eq!(run(|_| 0, |now| now.as_secs() >= 60), (false, 60));
    }

    /// The numbers the thread runs with, against the unit's own. That it is
    /// started, and that every long boot wait notes progress, is
    /// `tests/boot_deadline_wiring_guard.rs`.
    #[test]
    fn test_a_start_that_always_hangs_stays_under_the_units_start_limit() {
        let unit = include_str!("../../../deploy/systemd/tickvault.service");
        let setting = |name: &str| -> u64 {
            unit.lines()
                .find_map(|line| line.strip_prefix(name))
                .and_then(|value| value.trim().parse().ok())
                .expect(name)
        };
        assert!(unit.lines().any(|line| line == "Restart=always"));
        assert!(
            setting("StartLimitIntervalSec=") / NO_PROGRESS_LIMIT.as_secs()
                < setting("StartLimitBurst="),
            "a start that always hangs must not reach the unit's start limit"
        );
    }
}
