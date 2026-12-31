//! `--auto-restore`: put the last good build back after a crash loop.
//!
//! `tickvault-restore.service` runs this when `tickvault.service` fails
//! (`OnFailure=`). Until 2026-12-24 a build that passed its deploy and died
//! later stayed installed, and the autopilot started the same build again
//! every 15 minutes.
//!
//! It acts only when all of these hold, and otherwise changes nothing:
//! - systemd gave up on the app ([`UnitState::gave_up`]), not a stop;
//! - nobody switched the app off (`systemctl disable`, the kill switch);
//! - no deploy began within [`INSTALL_SECS`]; inside it, it waits, because the
//!   deploy restores by itself and must not mistake this for its own build;
//! - the installed build did not run the newest whole market session, nor the
//!   one before it when the newest session is broken (it may be crashing right
//!   now). One that did is good, so something else is wrong and older code
//!   would not help;
//! - `LAST_GOOD` is undamaged and differs from what is installed.
//!
//! When it could not bring an app back, the app is DOWN and held there by the
//! start limit. Until 2026-12-24 only a GitHub schedule (the autopilot, seen
//! hours late) started it again. Now [`restore_or_start_again`] waits
//! [`START_WAIT_POLLS`] and starts the same app itself, at most
//! [`MAX_STARTS_A_DAY`] times an IST day. Each new crash loop runs this again
//! through `OnFailure=`. A switched-off app and an ordinary stop stay down.
//!
//! Honest limits: after two broken session days in a row a build that was good
//! before them is replaced; a build that crashes fewer than about five times an hour
//! never reaches the start limit, so it is never replaced; a crash loop in the
//! first hour after a deploy waits for that hour to end; `LAST_GOOD` can be
//! some deploys old; a stop whose child processes lived two seconds longer
//! than the app, on an unproven build that had already been restarted, reads
//! as a crash loop; past the daily limit the app waits for the autopilot, the
//! next boot or a person.
use super::{
    APP, BACKUPS, Host, LAST_GOOD, Outcome, PREVIOUS, Result, UNIT, UnitState, checked_metadata,
    failure, load, read_regular_nofollow_capped, replace, restore_locked, say, session_proof,
    try_one_at_a_time, unchanged,
};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};
use tickvault_common::constants::IST_UTC_OFFSET_SECONDS;

/// The server ends a deploy command after an hour at the latest.
const INSTALL_SECS: u64 = 3_600;
/// Less than the unit's `RestartSec`, more than a stop takes after the exit.
const WAITED_US: u64 = 2_000_000;
/// Polls before the app is started again: 5 minutes.
const START_WAIT_POLLS: u32 = 60;
/// Starts by this tool on one IST day.
const MAX_STARTS_A_DAY: u32 = 8;
/// `<IST day number> <starts that day>`, beside the snapshots.
const STARTS: &str = "STARTS";

impl UnitState {
    /// Held down by the unit's start limit. `Result` alone does not say it:
    /// systemd keeps the first reason, so after real crashes it still reads
    /// `exit-code` or `signal`, and `start-limit-hit` only after clean exits.
    /// What is always true is that the unit had waited `RestartSec` after the
    /// process ended and was then refused; a failed stop has no such wait.
    fn gave_up(&self) -> bool {
        let waited = self.inactive_since_us.saturating_sub(self.main_exited_us);
        self.active == "failed"
            && (self.result == "start-limit-hit" || (self.restarts > 0 && waited >= WAITED_US))
    }
}

/// Seconds since the newest deploy began: it writes `PREVIOUS` first. A time
/// in the future (the clock was set back) counts as long ago.
fn install_age_secs(root: &Path) -> Option<u64> {
    let written = checked_metadata(&root.join(BACKUPS).join(PREVIOUS))
        .ok()??
        .modified()
        .ok()?;
    SystemTime::now()
        .duration_since(written)
        .ok()
        .map(|age| age.as_secs())
}

/// Waits WITHOUT holding `.restore-lock` while a deploy started within
/// [`INSTALL_SECS`] is still active, polling until either the app recovers
/// (returns `Ok(false)`) or the deploy window expires (returns `Ok(true)`).
/// Holding `.restore-lock` across this 1-hour wait would deadlock the deploy's
/// own `--restore-deploy` (which blocks on `one_at_a_time`).
fn wait_out_young_deploy(root: &Path, host: &impl Host) -> Result<bool> {
    let mut waited = false;
    while install_age_secs(root).is_some_and(|age| age < INSTALL_SECS) {
        let unit = host.show()?;
        if !unit.gave_up() || unit.unit_file == "disabled" {
            eprintln!(
                "DEPLOY_RESTORE: the app is switched off, or not held down by its start limit"
            );
            return Ok(false);
        }
        if !waited {
            say(
                root,
                "DEPLOY_RESTORE: the app crash-loops; a deploy began within the hour, so it is \
                 left to that deploy for now",
            );
            waited = true;
        }
        host.pause();
    }
    Ok(true)
}

/// Acquires `.restore-lock` only after [`wait_out_young_deploy`] finishes, and
/// drops it immediately if a brand-new deploy raced in before lock acquisition.
fn acquire_lock_after_young_deploy(
    root: &Path,
    host: &impl Host,
) -> Result<Option<Option<super::RestoreLock>>> {
    loop {
        if install_age_secs(root).is_some_and(|age| age < INSTALL_SECS)
            && !wait_out_young_deploy(root, host)?
        {
            return Ok(None);
        }
        let held = try_one_at_a_time(root)?;
        if install_age_secs(root).is_some_and(|age| age < INSTALL_SECS) {
            drop(held);
            continue;
        }
        return Ok(Some(held));
    }
}

/// `None`: there was nothing to do.
#[cfg(test)]
pub(in super::super) fn auto_restore(root: &Path, host: &impl Host) -> Result<Option<Outcome>> {
    let Some(_held) = acquire_lock_after_young_deploy(root, host)? else {
        return Ok(None);
    };
    auto_restore_locked(root, host)
}

fn auto_restore_locked(root: &Path, host: &impl Host) -> Result<Option<Outcome>> {
    let unit = host.show()?;
    if !unit.gave_up() || unit.unit_file == "disabled" {
        eprintln!("DEPLOY_RESTORE: the app is switched off, or not held down by its start limit");
        return Ok(None);
    }
    let good = load(root, LAST_GOOD)?;
    let mut same = true;
    for row in &good.rows {
        let saved = good.directory.join("files").join(&row.name);
        same &= unchanged(&saved, &root.join(&row.name), row)?;
    }
    if same {
        return Err(failure(
            "the app crash-loops and is already the last good build; the app is DOWN",
        ));
    }
    if session_proof::newest_full_session(root)
        .or_else(|| session_proof::full_session_before_newest(root))
        .is_some_and(|(build, _)| session_proof::is_build(&root.join(APP), &build))
    {
        return Err(failure(
            "the app crash-loops, but this build ran a whole session, so an older one is not \
             put back; the app is DOWN",
        ));
    }
    say(
        root,
        "DEPLOY_RESTORE: the installed build crash-loops and was never proven healthy",
    );
    restore_locked(root, host).map(Some)
}

/// Days since 1970 in IST.
fn ist_day() -> u64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    (now + u64::from(IST_UTC_OFFSET_SECONDS.unsigned_abs())) / 86_400
}

/// How often this tool started the app on `day`. No record, an unreadable one
/// or another day's counts as none: the wait still spaces the starts.
fn starts_on(root: &Path, day: u64) -> u32 {
    read_regular_nofollow_capped(&root.join(BACKUPS).join(STARTS), 64)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .and_then(|text| {
            let (at, count) = text.trim().split_once(' ')?;
            (at.parse::<u64>().ok()? == day).then(|| count.parse().ok())?
        })
        .unwrap_or(0)
}

/// Outcome of [`start_again`] / [`start_again_with_clock`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StartAgainOutcome {
    /// Cleared the start limit and issued `systemctl start --no-block`.
    Started,
    /// Unit legitimately self-recovered (`!unit.gave_up()`), was disabled by an
    /// operator, or a new deploy started during the wait — exit `Ok(())`.
    NoActionNeeded,
    /// Daily start cap (`MAX_STARTS_A_DAY`) already reached — app remains DOWN.
    DailyLimitReached,
}

/// Start an app that its start limit holds down.
fn start_again(root: &Path, host: &impl Host) -> Result<StartAgainOutcome> {
    start_again_with_clock(root, host, ist_day)
}

/// [`start_again`] with an injected IST-day clock: waits [`START_WAIT_POLLS`]
/// WITHOUT holding `.restore-lock` (so manual/CI `--restore-deploy` is never
/// blocked for 5 minutes), then re-acquires `.restore-lock` only around the
/// quick post-wait re-check, `STARTS` update, and `systemctl start`, and
/// recomputes `ist_day()` fresh after the wait so a midnight IST rollover
/// never writes or enforces a stale pre-wait day.
pub(super) fn start_again_with_clock(
    root: &Path,
    host: &impl Host,
    mut ist_day_fn: impl FnMut() -> u64,
) -> Result<StartAgainOutcome> {
    let pre_day = ist_day_fn();
    let pre_starts = starts_on(root, pre_day);
    if pre_starts >= MAX_STARTS_A_DAY {
        say(
            root,
            &format!("DEPLOY_RESTORE: the app was started {pre_starts} times today; it stays down"),
        );
        return Ok(StartAgainOutcome::DailyLimitReached);
    }
    for _ in 0..START_WAIT_POLLS {
        host.pause();
    }
    // If a new deploy started while waiting, yield cleanly without contending
    // for `.restore-lock` against that deploy's own restore.
    if install_age_secs(root).is_some_and(|age| age < INSTALL_SECS) {
        return Ok(StartAgainOutcome::NoActionNeeded);
    }
    // Re-acquire `.restore-lock` only around the quick post-wait re-check,
    // `STARTS` update, and `systemctl start`.
    let _held = try_one_at_a_time(root)?;
    // Asked again after the wait: a person or a deploy may have acted.
    let unit = host.show()?;
    if !unit.gave_up()
        || unit.unit_file == "disabled"
        || install_age_secs(root).is_some_and(|age| age < INSTALL_SECS)
    {
        return Ok(StartAgainOutcome::NoActionNeeded);
    }
    // Recompute the IST day fresh after the 5-minute wait so a midnight IST
    // boundary resets the daily counter instead of stamping yesterday's day.
    let day = ist_day_fn();
    let starts = starts_on(root, day);
    if starts >= MAX_STARTS_A_DAY {
        say(
            root,
            &format!("DEPLOY_RESTORE: the app was started {starts} times today; it stays down"),
        );
        return Ok(StartAgainOutcome::DailyLimitReached);
    }
    // A full disk must not keep the app down, so a failed write is no reason
    // to stop: the wait above still spaces the starts.
    let counted = format!("{day} {}", starts + 1);
    let _ = replace(&root.join(BACKUPS).join(STARTS), counted.as_bytes(), 0o600);
    // A plain start is refused until this clears the start limit.
    host.systemctl(&["reset-failed", UNIT])?;
    host.systemctl(&["start", "--no-block", UNIT])?;
    say(
        root,
        &format!(
            "DEPLOY_RESTORE: the app was down; started again ({} of {MAX_STARTS_A_DAY} today)",
            starts + 1
        ),
    );
    Ok(StartAgainOutcome::Started)
}

/// [`auto_restore`], and when that leaves the app down, start it again.
/// Waits out any young deploy (`< INSTALL_SECS`) WITHOUT holding `.restore-lock`
/// so the deploy's own `--restore-deploy` never deadlocks against this helper,
/// drops `.restore-lock` before the 5-minute `START_WAIT_POLLS` pause loop in
/// [`start_again`], and re-acquires `.restore-lock` only around the quick
/// post-wait re-check, `STARTS` update, and `systemctl start`.
pub(in super::super) fn restore_or_start_again(root: &Path, host: &impl Host) -> Result<()> {
    let Some(held) = acquire_lock_after_young_deploy(root, host)? else {
        return Ok(());
    };
    let Err(reason) = auto_restore_locked(root, host) else {
        return Ok(());
    };
    if install_age_secs(root).is_some_and(|age| age < INSTALL_SECS) {
        return Err(reason);
    }
    say(root, &reason);
    // Release `.restore-lock` before the 300 s `START_WAIT_POLLS` wait so
    // manual or CI `--restore-deploy` is never blocked for 5 minutes.
    drop(held);
    match start_again(root, host)? {
        StartAgainOutcome::Started | StartAgainOutcome::NoActionNeeded => Ok(()),
        StartAgainOutcome::DailyLimitReached => Err(failure("the app was not started again")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The numbers `systemctl show` gives, for each way a unit gets `failed`.
    #[test]
    fn test_regression_gave_up_reads_a_real_crash_loop_and_no_failed_stop() {
        let unit = |active: &str, result: &str, restarts: u32, exited: u64, inactive: u64| {
            UnitState::parse(&format!(
                "ActiveState={active}\nResult={result}\nNRestarts={restarts}\n\
                 ExecMainExitTimestampMonotonic={exited}\n\
                 InactiveEnterTimestampMonotonic={inactive}\n"
            ))
        };
        for result in ["exit-code", "signal", "core-dump", "watchdog"] {
            assert!(unit("failed", result, 5, 9_000_000, 12_000_100).gave_up());
        }
        // Five clean exits.
        assert!(unit("failed", "start-limit-hit", 5, 9_000_000, 12_000_100).gave_up());
        // A stop that had to be killed: failed when the process ended.
        assert!(!unit("failed", "timeout", 2, 9_000_000, 9_020_000).gave_up());
        assert!(!unit("failed", "exit-code", 0, 9_000_000, 12_000_100).gave_up());
        // Between two crashes, stopped, running, no answer.
        assert!(!unit("activating", "exit-code", 4, 9_000_000, 9_000_100).gave_up());
        assert!(!unit("inactive", "success", 0, 9_000_000, 9_000_100).gave_up());
        assert!(!unit("active", "success", 1, 9_000_000, 12_000_000).gave_up());
        assert!(!UnitState::default().gave_up());
    }

    /// The wait this reads is the unit's own `RestartSec`.
    #[test]
    fn test_the_unit_waits_longer_between_restarts_than_gave_up_asks_for() {
        let secs: u64 = include_str!("../../../../../deploy/systemd/tickvault.service")
            .lines()
            .find_map(|line| line.strip_prefix("RestartSec="))
            .and_then(|value| value.trim().parse().ok())
            .unwrap();
        assert!(secs * 1_000_000 > WAITED_US);
    }
}
