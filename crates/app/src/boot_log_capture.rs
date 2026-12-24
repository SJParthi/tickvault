//! Keeps the log lines written before logging is on (2026-12-24 audit).
//!
//! `main` installs its log subscriber after the config load, the WAL claim,
//! the boot WAL replay and the WAL open. Until this date every `error!`,
//! `warn!` and `info!` before that point went nowhere, among them the coded
//! WS-SPILL-02 `boot_replay_failed` line its runbook says pages, and the
//! LOUD-EXPIRY warning in the config check. [`start_early_log`] holds those
//! lines in memory; [`EarlyLines::write_early_lines`] writes them once the
//! real subscriber is up, at their own level, with their own `code` and
//! `source`, so the coded filters read them like any other line.
//!
//! # Honest limits
//!
//! - The capture is thread-local: it sees `async_main`'s own thread, which
//!   runs every boot step up to the subscriber. A task or thread started
//!   before that point still logs nowhere until the subscriber is up.
//! - At most [`EARLY_LINES_MAX`] lines are kept; the rest are counted.
//! - The other fields of a held line come back as one text field,
//!   `early_fields`; its original target and time are `early_target` and
//!   `logged_at`.
//! - They are written from one place, so `errors.jsonl` keeps one ERROR line
//!   per `code` and `source` a second (`log_coalescer`). `app.log` keeps all.
//! - A boot that ends before the subscriber is up writes none of them. The
//!   reason it ended is written by [`crate::boot_fatal`].
//!
//! Cold path: boot only, and gone before the first socket is dialled.

use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use tracing::field::{Field, Visit};
use tracing::{Event, Level, Metadata, Subscriber};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt as _};

/// Most early lines kept. A normal boot writes well under a hundred.
const EARLY_LINES_MAX: usize = 512;

/// Only this workspace's own lines are kept. An AWS client logs its access
/// key id at INFO, and the filter that hides it is not installed yet.
const OWN_TARGET_PREFIX: &str = "tickvault";

/// Set once the real log subscriber is installed.
static LOGGING_IS_ON: AtomicBool = AtomicBool::new(false);

/// Whether the real log subscriber is installed. The early capture does not
/// count: what it holds is lost if the boot ends first.
#[must_use]
pub fn logging_is_on() -> bool {
    LOGGING_IS_ON.load(Ordering::Acquire)
}

/// One line written before logging was on.
#[derive(Debug, Clone)]
struct EarlyLine {
    level: Level,
    target: String,
    at: chrono::DateTime<chrono::Utc>,
    text: LineText,
}

/// The fields of one event. `code` and `source` are kept apart because the
/// log filters read them; everything else is one text.
#[derive(Debug, Clone, Default)]
struct LineText {
    code: Option<String>,
    source: Option<String>,
    message: String,
    fields: String,
}

impl LineText {
    fn put(&mut self, name: &str, value: String) {
        match name {
            "code" => self.code = Some(value),
            "source" => self.source = Some(value),
            "message" => self.message = value,
            other => {
                let gap = if self.fields.is_empty() { "" } else { " " };
                // Writing to a String cannot fail.
                let _cannot_fail = write!(self.fields, "{gap}{other}={value}");
            }
        }
    }
}

impl Visit for LineText {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.put(field.name(), value.to_string());
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.put(field.name(), format!("{value:?}"));
    }
}

/// What the capture has seen so far.
#[derive(Debug, Default)]
struct Held {
    lines: Vec<EarlyLine>,
    not_kept: u64,
}

/// The layer that holds the lines.
struct HoldLines(Arc<Mutex<Held>>);

impl<S: Subscriber> Layer<S> for HoldLines {
    fn enabled(&self, metadata: &Metadata<'_>, _ctx: Context<'_, S>) -> bool {
        metadata.is_event()
            && *metadata.level() <= Level::INFO
            && metadata.target().starts_with(OWN_TARGET_PREFIX)
    }

    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        // Rendered before the lock is taken: a field's own `Debug` code must
        // never run while it is held.
        let mut text = LineText::default();
        event.record(&mut text);
        let line = EarlyLine {
            level: *event.metadata().level(),
            target: event.metadata().target().to_string(),
            at: chrono::Utc::now(),
            text,
        };
        let mut held = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if held.lines.len() < EARLY_LINES_MAX {
            held.lines.push(line);
        } else {
            held.not_kept = held.not_kept.saturating_add(1);
        }
    }
}

/// The running capture. Dropping it stops the capture and loses the lines.
#[must_use = "dropping it loses every line written before logging is on"]
pub struct EarlyLog {
    held: Arc<Mutex<Held>>,
    guard: tracing::subscriber::DefaultGuard,
}

/// Starts holding this thread's log lines. Call it once, as the first boot
/// step after the panic hook.
pub fn start_early_log() -> EarlyLog {
    let held = Arc::new(Mutex::new(Held::default()));
    let guard = tracing::subscriber::set_default(
        tracing_subscriber::registry().with(HoldLines(Arc::clone(&held))),
    );
    EarlyLog { held, guard }
}

impl EarlyLog {
    /// Stops the capture and returns what it held. Must run BEFORE the real
    /// subscriber is installed: while the capture lives, this thread logs to
    /// it and not to the global subscriber.
    pub fn stop_early_log(self) -> EarlyLines {
        drop(self.guard);
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        EarlyLines(std::mem::take(&mut *held))
    }
}

/// The lines a stopped capture held, waiting for the real subscriber.
#[must_use = "write them once the log subscriber is installed"]
pub struct EarlyLines(Held);

impl EarlyLines {
    /// Writes the held lines, oldest first, and marks logging as on. Call it
    /// right after the subscriber's `.init()`.
    pub fn write_early_lines(self) {
        LOGGING_IS_ON.store(true, Ordering::Release);
        for line in &self.0.lines {
            write_line(line);
        }
        if self.0.not_kept > 0 {
            tracing::warn!(
                not_kept = self.0.not_kept,
                kept = self.0.lines.len(),
                "boot wrote more lines before logging was on than were kept; the rest are gone"
            );
        }
    }
}

/// Writes one held line at its own level. `code` is the line's own, already
/// an `ErrorCode` string at the site that wrote it; a line without one is
/// written without one.
fn write_line(line: &EarlyLine) {
    let code = line.text.code.as_deref();
    let source = line.text.source.as_deref();
    let early_target = line.target.as_str();
    let early_fields = line.text.fields.as_str();
    let logged_at = line.at.to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
    let logged_at = logged_at.as_str();
    let message = &line.text.message;
    if line.level == Level::ERROR {
        tracing::error!(
            code = code,
            source = source,
            early_target,
            logged_at,
            early_fields,
            "{message}"
        );
    } else if line.level == Level::WARN {
        tracing::warn!(
            code = code,
            source = source,
            early_target,
            logged_at,
            early_fields,
            "{message}"
        );
    } else {
        tracing::info!(
            code = code,
            source = source,
            early_target,
            logged_at,
            early_fields,
            "{message}"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs `write` under a fresh capture and returns what it held.
    fn held_by(write: impl FnOnce()) -> Held {
        let log = start_early_log();
        write();
        log.stop_early_log().0
    }

    #[test]
    fn test_start_early_log_and_stop_early_log_hold_coded_lines_with_their_fields() {
        let held = held_by(|| {
            tracing::error!(
                code =
                    tickvault_common::error_code::ErrorCode::WsSpill02FrameDropped.code_str(),
                source = "boot_replay_failed",
                dir = %"data/ws_wal",
                tries = 2,
                "replay failed {}", 7
            );
            tracing::info!("plain");
            tracing::debug!("too detailed to keep");
            tracing::info!(target: "aws_config::profile", access_key_id = "x", "not ours");
        });
        assert_eq!(held.lines.len(), 2, "{held:?}");
        assert_eq!(held.not_kept, 0);
        let first = &held.lines[0];
        assert_eq!(first.level, Level::ERROR);
        assert!(first.target.starts_with("tickvault_app"));
        assert_eq!(first.text.code.as_deref(), Some("WS-SPILL-02"));
        assert_eq!(first.text.source.as_deref(), Some("boot_replay_failed"));
        assert_eq!(first.text.message, "replay failed 7");
        assert_eq!(first.text.fields, "dir=data/ws_wal tries=2");
        assert_eq!(held.lines[1].text.message, "plain");
        assert_eq!(held.lines[1].text.code, None);
    }

    #[test]
    fn test_early_lines_past_the_limit_are_counted_not_kept() {
        let held = held_by(|| {
            for line in 0..EARLY_LINES_MAX + 3 {
                tracing::info!(line, "one of many");
            }
        });
        assert_eq!(held.lines.len(), EARLY_LINES_MAX);
        assert_eq!(held.not_kept, 3);
    }

    #[test]
    fn test_regression_write_early_lines_reaches_the_real_subscriber_and_logging_is_on() {
        let log = start_early_log();
        tracing::error!(
            code = tickvault_common::error_code::ErrorCode::WsSpill02FrameDropped.code_str(),
            source = "boot_replay_failed",
            dir = %"data/ws_wal",
            "STAGE-C: WAL replay failed"
        );
        tracing::warn!("an uncoded warning");
        let lines = log.stop_early_log();

        // A second capture stands in for the real subscriber.
        let real = start_early_log();
        lines.write_early_lines();
        assert!(logging_is_on());
        let written = real.stop_early_log().0.lines;
        assert_eq!(written.len(), 2);
        assert_eq!(written[0].level, Level::ERROR);
        assert_eq!(written[0].text.code.as_deref(), Some("WS-SPILL-02"));
        assert_eq!(
            written[0].text.source.as_deref(),
            Some("boot_replay_failed")
        );
        assert_eq!(written[0].text.message, "STAGE-C: WAL replay failed");
        assert!(written[0].text.fields.contains("dir=data/ws_wal"));
        assert_eq!(written[1].level, Level::WARN);
        assert_eq!(written[1].text.code, None, "no code is invented");
    }
}
