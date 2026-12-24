//! Losses counted while the app was stopping, carried to the next start (audit
//! 2026-12-24).
//!
//! A few "lost while stopping" counters go up only in the last seconds before
//! the process ends. `/metrics` is read once a minute, so the process was
//! usually gone before anyone read them and the alarms built on them stayed
//! quiet. At the end of a stop their values are saved in one small file with
//! the reason for the stop; the next start adds them to the same counters and
//! logs one line.
//!
//! They are added only after [`CARRYOVER_AFTER_TALLIES`] rounds of the metrics
//! tally thread: the alarm pipeline drops each series' first reading as its
//! baseline, so an increase before the second reading would be lost again.
//!
//! # Honest limits
//!
//! * A stop that took longer than one reading may have been read already; those
//!   losses are then counted twice (reads high, never low).
//! * A killed process saves nothing. The next start still replays the frame log.
//! * A stop inside the first minutes of a start adds its own counts to the file
//!   it has not read yet.
//! * What a start added from the stop before it is taken off again when it
//!   saves its own losses, so one loss is carried once and not every day.
//!
//! Cold: one metrics render and one small file per stop, one read per start.

use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;

use metrics_exporter_prometheus::PrometheusHandle;
use tickvault_common::error_code::ErrorCode;
use tickvault_storage::depth_persistence::DEPTH_RESCUE_ABANDONED_COUNTER;
use tickvault_storage::tick_persistence::TICK_RESCUE_ABANDONED_COUNTER;
use tickvault_storage::ws_frame_spill::WAL_SPILL_SHUTDOWN_INCOMPLETE_COUNTER;
use tracing::{info, warn};

use crate::dhan_feed_stack::OFFLOAD_SHUTDOWN_INCOMPLETE_COUNTER;

const CARRYOVER_PATH: &str = "data/state/shutdown-loss.json";

/// Rounds of the metrics tally thread (30 s each) before the saved losses are
/// added, so `/metrics` has been read at least twice.
pub const CARRYOVER_AFTER_TALLIES: u32 = 5;

/// Longest the stop waits for the save: a stalled disk must not eat the stop
/// budget (`shutdown_budget_fits_systemd_guard`).
pub const SHUTDOWN_LOSS_SAVE_BUDGET_SECS: u64 = 1;
const SAVE_BUDGET: Duration = Duration::from_secs(SHUTDOWN_LOSS_SAVE_BUDGET_SECS);

/// The counters that only a stop increments, with their `writer` label.
const STOP_ONLY_COUNTERS: [(&str, Option<&str>); 5] = [
    (OFFLOAD_SHUTDOWN_INCOMPLETE_COUNTER, Some("tick")),
    (OFFLOAD_SHUTDOWN_INCOMPLETE_COUNTER, Some("depth")),
    (TICK_RESCUE_ABANDONED_COUNTER, Some("tick")),
    (WAL_SPILL_SHUTDOWN_INCOMPLETE_COUNTER, None),
    (DEPTH_RESCUE_ABANDONED_COUNTER, Some("depth")),
];

type Losses = [u64; STOP_ONLY_COUNTERS.len()];

#[derive(serde::Serialize, serde::Deserialize)]
struct Carryover {
    /// Why the process stopped (the signal or the reason the app gave).
    stop_reason: String,
    stopped_at_unix_secs: i64,
    /// In [`STOP_ONLY_COUNTERS`] order.
    losses: Losses,
}

static METRICS: OnceLock<PrometheusHandle> = OnceLock::new();

/// What this process added from the stop before it. Those counts sit in the
/// same counters as this process's own.
static ADDED: OnceLock<Losses> = OnceLock::new();

/// Keeps the metrics handle for [`save_at_stop`]. Called once at start.
pub fn remember_metrics(handle: &PrometheusHandle) {
    let _already_set = METRICS.set(handle.clone());
}

/// Reads the stop-only counters out of a `/metrics` page.
fn losses_in(metrics_text: &str) -> Losses {
    STOP_ONLY_COUNTERS.map(|(name, writer)| {
        let label = writer.map(|w| format!("writer=\"{w}\""));
        metrics_text
            .lines()
            .filter_map(|line| line.strip_prefix(name))
            .filter(|rest| rest.starts_with(['{', ' ']))
            .filter(|rest| label.as_ref().is_none_or(|l| rest.contains(l.as_str())))
            .filter_map(|rest| rest.rsplit(' ').next()?.parse::<u64>().ok())
            .fold(0, u64::saturating_add)
    })
}

/// What this process lost itself: its counters less what it added from the
/// stop before it. Saving the sum would report one loss again on every start.
fn own_losses(mut counted: Losses, added: Losses) -> Losses {
    for (loss, old) in counted.iter_mut().zip(added) {
        *loss = loss.saturating_sub(old);
    }
    counted
}

fn read(path: &Path) -> std::io::Result<Option<Carryover>> {
    match std::fs::read(path) {
        Ok(body) => serde_json::from_slice(&body)
            .map(Some)
            .map_err(std::io::Error::other),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

/// Saves `losses`, added to any the last start never got round to reading.
fn save(path: &Path, stop_reason: &str, now_unix_secs: i64, losses: Losses) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut losses = losses;
    if let Ok(Some(unread)) = read(path) {
        for (loss, old) in losses.iter_mut().zip(unread.losses) {
            *loss = loss.saturating_add(old);
        }
    }
    let body = serde_json::to_vec(&Carryover {
        stop_reason: stop_reason.to_owned(),
        stopped_at_unix_secs: now_unix_secs,
        losses,
    })
    .map_err(std::io::Error::other)?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    let mut file = std::fs::File::create(&tmp)?;
    file.write_all(&body)?;
    file.sync_all()?;
    std::fs::rename(&tmp, path)?;
    match path.parent() {
        Some(dir) => std::fs::File::open(dir)?.sync_all(),
        None => Ok(()),
    }
}

/// Takes the saved losses and removes the file, so they are added once. The
/// file goes first: a crash between the two steps loses a count, never doubles
/// it.
fn take(path: &Path) -> std::io::Result<Option<Carryover>> {
    let saved = read(path);
    if !matches!(saved, Ok(None)) {
        std::fs::remove_file(path)?;
    }
    saved
}

/// [`save`] on its own thread, waited for at most [`SAVE_BUDGET`].
fn save_within_budget(stop_reason: &str, now: i64, losses: Losses) -> std::io::Result<()> {
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let stop_reason = stop_reason.to_owned();
    std::thread::Builder::new()
        .name("tv-stop-loss".to_owned())
        .spawn(move || {
            let _reader_gave_up =
                tx.send(save(Path::new(CARRYOVER_PATH), &stop_reason, now, losses));
        })?;
    rx.recv_timeout(SAVE_BUDGET)
        .unwrap_or_else(|err| Err(std::io::Error::other(err)))
}

/// Saves what the stop itself lost. Called once every writer is
/// closed, before the bounded waits that follow.
pub fn save_at_stop(stop_reason: &str) {
    let Some(metrics) = METRICS.get() else {
        return;
    };
    let added = ADDED.get().copied().unwrap_or_default();
    let losses = own_losses(losses_in(&metrics.render()), added);
    let now = chrono::Utc::now().timestamp();
    let saved =
        tickvault_storage::off_worker::off_worker(|| save_within_budget(stop_reason, now, losses));
    if let Err(err) = saved {
        // APPROVED: a second copy of counts; each loss logged its own coded error when it happened.
        warn!(
            code = ErrorCode::HotPath02WriterQueueDrop.code_str(),
            source = "shutdown_loss_not_saved",
            path = CARRYOVER_PATH,
            ?losses,
            %err,
            "the losses this stop counted could not be saved for the next start: only this line \
             and the lines above it report them"
        );
    }
}

/// Adds the previous stop's losses to this process's counters and logs them.
/// Returns how many were added. Called once per start.
pub fn add_previous_stop_losses() -> u64 {
    let added = add_from(Path::new(CARRYOVER_PATH));
    let _already_set = ADDED.set(added);
    total(added)
}

fn total(losses: Losses) -> u64 {
    losses.into_iter().fold(0, u64::saturating_add)
}

/// Returns what was added to the counters.
fn add_from(path: &Path) -> Losses {
    let saved = match take(path) {
        Ok(Some(saved)) => saved,
        Ok(None) => return Losses::default(),
        Err(err) => {
            // APPROVED: a read of that second copy; each loss was logged by the stop that had it.
            warn!(
                code = ErrorCode::HotPath02WriterQueueDrop.code_str(),
                source = "shutdown_loss_unreadable",
                path = %path.display(),
                %err,
                "the losses the previous stop saved could not be read: they are missing from \
                 this process's counters"
            );
            return Losses::default();
        }
    };
    if total(saved.losses) == 0 {
        info!(
            stop_reason = %saved.stop_reason,
            stopped_at_unix_secs = saved.stopped_at_unix_secs,
            "the previous stop lost nothing"
        );
        return Losses::default();
    }
    for ((name, writer), loss) in STOP_ONLY_COUNTERS.into_iter().zip(saved.losses) {
        if loss == 0 {
            continue;
        }
        match writer {
            Some(writer) => metrics::counter!(name, "writer" => writer).increment(loss),
            None => metrics::counter!(name).increment(loss),
        }
    }
    warn!(
        code = ErrorCode::HotPath02WriterQueueDrop.code_str(),
        source = "previous_stop_losses",
        stop_reason = %saved.stop_reason,
        stopped_at_unix_secs = saved.stopped_at_unix_secs,
        losses = ?saved.losses,
        total = total(saved.losses),
        "the previous stop lost data while closing; its counts are now added to this process's \
         counters (tick writer, depth writer, tick rescue thread, frame log records, depth rescue \
         thread)"
    );
    saved.losses
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("tv-stop-loss-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("shutdown-loss.json")
    }

    #[test]
    fn losses_in_reads_each_writer_apart_and_ignores_longer_names() {
        let page = "# TYPE tv_offload_writer_shutdown_incomplete_total counter\n\
             tv_offload_writer_shutdown_incomplete_total{writer=\"tick\"} 1\n\
             tv_offload_writer_shutdown_incomplete_total{writer=\"depth\"} 2\n\
             tv_tick_rescue_abandoned_total{host=\"x\",writer=\"tick\"} 3\n\
             tv_wal_spill_shutdown_incomplete_total 40\n\
             tv_depth_rescue_abandoned_total{writer=\"depth\"} 5\n\
             tv_wal_spill_shutdown_incomplete_total_other 900\n";
        assert_eq!(losses_in(page), [1, 2, 3, 40, 5]);
        assert_eq!(losses_in(""), Losses::default());
    }

    /// A stop that gave up on the depth rescue thread alone was reported by
    /// the next start as "the previous stop lost nothing".
    #[test]
    fn test_regression_an_abandoned_depth_rescue_is_a_loss() {
        let page = format!("{DEPTH_RESCUE_ABANDONED_COUNTER}{{writer=\"depth\"}} 1\n");
        assert_eq!(total(losses_in(&page)), 1);
    }

    /// Regression (2026-12-24): a loss counted in the last seconds of a stop
    /// was never seen by the once-a-minute reader. The next start shows it on
    /// the same counters, once.
    #[test]
    fn test_regression_a_stops_losses_reach_the_next_starts_counters_once() {
        let path = temp_file("carry");
        save(&path, "SIGTERM", 1_798_110_000, [1, 0, 0, 25, 1]).expect("save");
        // Stopped again before the file was read: the counts add up.
        save(&path, "self_restart", 1_798_110_060, [0, 2, 0, 5, 0]).expect("save");

        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            assert_eq!(add_from(&path), [1, 2, 0, 30, 1]);
            assert_eq!(total(add_from(&path)), 0, "a second read adds nothing");
        });
        let counted = losses_in(&handle.render());
        assert_eq!(counted, [1, 2, 0, 30, 1]);
        // This process then stops with one frame lost: only that is carried on.
        assert_eq!(own_losses(counted, [1, 2, 0, 29, 1]), [0, 0, 0, 1, 0]);
        let _ = std::fs::remove_dir_all(path.parent().expect("dir"));
    }

    #[test]
    fn a_clean_stop_and_a_damaged_file_add_nothing_and_are_removed() {
        let path = temp_file("clean");
        save(&path, "SIGTERM", 1_798_110_000, Losses::default()).expect("save");
        assert_eq!(add_from(&path), Losses::default());
        assert!(!path.exists());
        std::fs::write(&path, b"{\"stop").expect("cut short");
        assert_eq!(add_from(&path), Losses::default());
        assert!(!path.exists(), "a damaged file is not read for ever");
        let _ = std::fs::remove_dir_all(path.parent().expect("dir"));
    }
}
