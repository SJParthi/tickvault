//! Which version is running, said by the running program itself.
//!
//! - [`log_starting`]: the first log line of every boot names the exact
//!   build, so an old log answers "which version was this?".
//! - [`spawn_installed_version_note`]: the installed-version note
//!   (`/tickvault/<env>/deploy/binary-git-sha`) follows what really runs. The
//!   deploy job writes it after a good install; a put-back to an earlier
//!   build, by the job or by hand, left it naming the build that was removed.
//!
//! Honest limit: after a put-back the note is right only once the earlier
//! build has run for [`NOTE_AFTER_SECS`]. The permission to write it lands
//! with the next infrastructure apply; until then the write fails with one
//! `warn!` a boot and the deploy job's note stands.

use std::path::Path;
use std::time::Duration;

use tickvault_common::build_info::{BUILD_GIT_SHA, build_git_sha_short};
use tracing::{info, warn};

/// Local gauge, always 1, whose `sha` label is the short build name.
pub const BUILD_INFO_GAUGE: &str = "tv_build_info";

/// Only the program at this path writes the note: a developer's own build
/// reads the same `prod` settings and must never claim to be installed.
const INSTALLED_BINARY: &str = "/opt/tickvault/bin/tickvault";

/// Uptime before the note is written. The boot reconciler compares the note
/// with this build to tell a deploy from a crash (at most about 12 minutes
/// after boot), so the note must not move before it has read it.
pub const NOTE_AFTER_SECS: u64 = 1_800;

const _: () = assert!(
    NOTE_AFTER_SECS
        > crate::feed_scoreboard_boot::PROCESS_DEATH_RECONCILE_DELAY_SECS
            + crate::feed_scoreboard_boot::PROCESS_DEATH_RECONCILE_POLL_INTERVAL_SECS
                * crate::feed_scoreboard_boot::PROCESS_DEATH_RECONCILE_MAX_ATTEMPTS as u64
            + 300,
    "the boot reconciler must have read the note before it is rewritten"
);

const SSM_TIMEOUT_SECS: u64 = 10;

/// The first line of a boot, with the exact build, and the build gauge.
pub fn log_starting(config_file: &str, metrics_port: u16, tracing_enabled: bool) {
    metrics::gauge!(BUILD_INFO_GAUGE, "sha" => build_git_sha_short()).set(1.0);
    info!(
        version = env!("CARGO_PKG_VERSION"),
        git_sha = BUILD_GIT_SHA,
        config_file,
        metrics_port,
        tracing_enabled,
        "tickvault starting"
    );
}

/// Whether this program is the installed one with a known build. Pure.
fn is_installed_build(exe: &Path, sha: &str) -> bool {
    exe == Path::new(INSTALLED_BINARY)
        && sha.len() == 40
        && sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Whether the file this process runs is still the installed one.
fn running_installed_build() -> bool {
    std::env::current_exe().is_ok_and(|exe| is_installed_build(&exe, BUILD_GIT_SHA))
}

/// Writes this build into the installed-version note once, after
/// [`NOTE_AFTER_SECS`], when the note names another build.
pub fn spawn_installed_version_note() {
    if !running_installed_build() {
        return;
    }
    tokio::spawn(async {
        tokio::time::sleep(Duration::from_secs(NOTE_AFTER_SECS)).await;
        // A deploy can have replaced the file while this process waited: its
        // own path then ends in " (deleted)", and the note is the deploy's.
        if !running_installed_build() {
            return;
        }
        match write_note().await {
            Ok(false) => {}
            Ok(true) => info!(
                git_sha = BUILD_GIT_SHA,
                "the installed-version note named another build and now names this one"
            ),
            // APPROVED: a label, not data: the deploy job's note stands and the next boot tries again
            Err(reason) => warn!(
                %reason,
                git_sha = BUILD_GIT_SHA,
                "the installed-version note could not be checked or written; it may name a build \
                 that is not running"
            ),
        }
    });
}

/// `Ok(true)` when the note was rewritten, `Ok(false)` when it already named
/// this build.
async fn write_note() -> Result<bool, String> {
    use tickvault_core::auth::secret_manager::{create_ssm_client_public, resolve_environment};
    let limit = Duration::from_secs(SSM_TIMEOUT_SECS);
    let env = resolve_environment().map_err(|err| err.to_string())?;
    let name = format!("/tickvault/{env}/deploy/binary-git-sha");
    let ssm = tokio::time::timeout(limit, create_ssm_client_public())
        .await
        .map_err(|_| "the settings client timed out".to_string())?;
    let read = tokio::time::timeout(limit, ssm.get_parameter().name(&name).send())
        .await
        .map_err(|_| "the read timed out".to_string())?
        .map_err(|err| aws_sdk_ssm::error::DisplayErrorContext(&err).to_string())?;
    if read.parameter().and_then(|p| p.value()) == Some(BUILD_GIT_SHA) {
        return Ok(false);
    }
    let put = ssm
        .put_parameter()
        .name(&name)
        .value(BUILD_GIT_SHA)
        .r#type(aws_sdk_ssm::types::ParameterType::String)
        .overwrite(true)
        .send();
    tokio::time::timeout(limit, put)
        .await
        .map_err(|_| "the write timed out".to_string())?
        .map_err(|err| aws_sdk_ssm::error::DisplayErrorContext(&err).to_string())?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<u8>>>);

    impl Write for Captured {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("log").extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn test_log_starting_names_the_exact_build() {
        let log = Captured::default();
        let sink = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || sink.clone())
            .with_ansi(false)
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            log_starting("config/base.toml", 9_091, false);
        });
        let line = String::from_utf8(log.0.lock().expect("log").clone()).expect("utf8");
        assert!(line.contains("tickvault starting"), "{line}");
        assert!(
            line.contains(BUILD_GIT_SHA),
            "the line must name the build: {line}"
        );
    }

    /// No runtime here: starting a task would panic.
    #[test]
    fn test_spawn_installed_version_note_starts_nothing_for_a_test_binary_no_panic() {
        spawn_installed_version_note();
    }

    #[test]
    fn test_is_installed_build_refuses_a_developer_copy_and_an_unknown_build() {
        let sha = "0123456789abcdef0123456789abcdef01234567";
        let installed = Path::new(INSTALLED_BINARY);
        assert!(is_installed_build(installed, sha));
        assert!(!is_installed_build(
            Path::new("target/release/tickvault"),
            sha
        ));
        // What Linux reports once a deploy has replaced the running file.
        assert!(!is_installed_build(
            Path::new("/opt/tickvault/bin/tickvault (deleted)"),
            sha
        ));
        assert!(!is_installed_build(installed, "unknown"));
        assert!(!is_installed_build(installed, &sha.to_uppercase()));
    }
}
