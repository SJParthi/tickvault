//! The owner's trading buttons in the app (practice trading only): the boot
//! read, and what the live paper chain shares with the order runtime. The
//! state itself is `tickvault_common::owner_control`; the runtime's half is
//! `order_runtime::owner_arm`.
//!
//! `[trading_control] enabled = false` (the default) leaves every gate open
//! and every button refused, so paper orders behave exactly as before.

use std::path::Path;

use tickvault_common::config::ApplicationConfig;
use tickvault_common::error_code::ErrorCode;
use tickvault_common::owner_control::{
    EntryBlock, LoadedDoc, OWNER_CONTROL_PATH, OwnerControl, read_doc,
};
use tracing::{error, info, warn};

/// Reject reason: the owner stopped all new trades.
pub const REASON_OWNER_STOP: &str = "owner_stop_all";
/// Reject reason: the owner paused this strategy.
pub const REASON_OWNER_PAUSED: &str = "owner_paused";
/// Reason on the rows of an exit the close-everything button asked for.
pub const REASON_OWNER_CLOSE: &str = "owner_close_all";
/// The runtime's own refusals: the `refused:` prefix makes the daily paper
/// report count them as runtime rejects.
const RUNTIME_REASON_OWNER_STOP: &str = "refused:owner_stop_all";
const RUNTIME_REASON_OWNER_PAUSED: &str = "refused:owner_paused";
/// Seconds between two close-everything exits for one instrument.
pub const OWNER_CLOSE_RETRY_SECS: i64 = 5;

/// The state production code reads.
#[cfg(not(test))]
#[must_use]
// TEST-EXEMPT: one-line accessor of the process-wide state; its static has no test-visible behaviour
pub(crate) fn default_control() -> &'static OwnerControl {
    &tickvault_common::owner_control::OWNER
}

/// Test build: a fresh private state per call, so one test's stop never
/// blocks another test's entries.
#[cfg(test)]
#[must_use]
// TEST-EXEMPT: test seam, used by every owner test
pub(crate) fn default_control() -> &'static OwnerControl {
    Box::leak(Box::new(OwnerControl::new()))
}

/// The chain's reject reason for `block`.
#[must_use]
pub const fn chain_reason(block: EntryBlock) -> &'static str {
    match block {
        EntryBlock::StoppedAll => REASON_OWNER_STOP,
        EntryBlock::Paused => REASON_OWNER_PAUSED,
    }
}

/// The runtime's reject reason for `block`.
#[must_use]
pub const fn runtime_reason(block: EntryBlock) -> &'static str {
    match block {
        EntryBlock::StoppedAll => RUNTIME_REASON_OWNER_STOP,
        EntryBlock::Paused => RUNTIME_REASON_OWNER_PAUSED,
    }
}

/// Whether a reject reason (up to its first `;`) is one of the chain's owner
/// refusals: a held entry refused at its finish took no shares.
#[must_use]
pub fn is_chain_owner_reason(reason: &str) -> bool {
    matches!(
        reason.split(';').next(),
        Some(REASON_OWNER_STOP | REASON_OWNER_PAUSED)
    )
}

/// Reads the owner's saved stop and pauses, before the first order. Cold,
/// once per process.
pub fn boot(config: &ApplicationConfig) {
    boot_with(
        default_control(),
        config.trading_control.enabled,
        Path::new(OWNER_CONTROL_PATH),
        crate::live_fill::wall_ist_ns(),
    );
}

/// [`boot`] against a given state and file (the test seam).
fn boot_with(control: &OwnerControl, enabled: bool, path: &Path, now_ist_ns: i64) {
    if !enabled {
        // Say so when switching the buttons off also lifts a saved stop.
        let held = match read_doc(path) {
            LoadedDoc::Doc(doc) => doc.stop.is_some() || !doc.paused.is_empty(),
            LoadedDoc::Absent => false,
            LoadedDoc::Unreadable(_) => true,
        };
        if held {
            warn!(
                "trading buttons: switched off in the config while a saved stop or pause \
                 exists; it is not applied"
            );
        }
        return;
    }
    match control.load(path, now_ist_ns) {
        LoadedDoc::Unreadable(why) => error!(
            code = ErrorCode::OrderReady01GateRefused.code_str(),
            source = "owner_control_unreadable",
            %why,
            "trading buttons: the saved state could not be read, so new paper trades start \
             STOPPED until the owner resumes; paused strategies are not known"
        ),
        LoadedDoc::Absent | LoadedDoc::Doc(_) => info!(
            stopped = control.is_stopped(),
            seq = control.seq(),
            "trading buttons: on"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tickvault_common::owner_control::Action;

    #[test]
    fn test_boot_with_reads_a_saved_stop_only_when_switched_on() {
        let dir = std::env::temp_dir().join(format!("tv-owner-boot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("s.json");
        let first = default_control();
        boot_with(first, true, &path, 1);
        assert!(first.is_enabled() && !first.is_stopped());
        assert!(first.apply(&Action::Stop, "a", 2).is_ok_and(|a| a.saved));

        let on = default_control();
        boot_with(on, true, &path, 3);
        assert!(on.is_stopped(), "a stop survives a restart");

        let off = default_control();
        boot_with(off, false, &path, 3);
        assert!(!off.is_enabled() && !off.is_stopped());

        std::fs::write(&path, "damaged").expect("write"); // APPROVED: test
        let damaged = default_control();
        boot_with(damaged, true, &path, 4);
        assert!(damaged.is_stopped(), "an unreadable file starts stopped");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_chain_reason_runtime_reason_and_is_chain_owner_reason() {
        for b in [EntryBlock::StoppedAll, EntryBlock::Paused] {
            assert!(is_chain_owner_reason(chain_reason(b)));
            assert!(is_chain_owner_reason(&format!("{};x=1", chain_reason(b))));
            assert!(runtime_reason(b).starts_with("refused:"));
            assert!(!is_chain_owner_reason(runtime_reason(b)));
        }
        assert!(!is_chain_owner_reason(REASON_OWNER_CLOSE));
    }
}
