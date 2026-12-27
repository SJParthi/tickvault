//! Keep the restore tool's result lines where they can be found later. SSM
//! keeps only the first 24,000 characters of a deploy's output and the long
//! journal dumps come first, so the lines that say whether an earlier build
//! came back were lost. They are appended to the app's newest hourly log
//! file, which the log shipper already sends to `/tickvault/<env>/app`, under
//! one code: a search for `DEPLOY_RESTORE` finds every put-back.
//!
//! Best effort, never a reason to fail a restore. The level is WARN, so no
//! alarm reads these lines; the deploy workflow already sends the message.
//! Honest limits: with no app log on the box nothing is created (a file owned
//! by root would stop the app's own log), and a line whose shipper is down
//! stays only on the box.
use super::deploy_backup::checked_metadata;
use chrono::{FixedOffset, NaiveDate, SecondsFormat, Utc};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use tickvault_common::constants::IST_UTC_OFFSET_SECONDS;

pub(super) const LOGS: &str = "opt/tickvault/data/logs/machine";
/// `app.YYYY-MM-DD-HH`, the names the log shipper reads (`app.2*`).
pub(super) const APP_LOG: &str = "app.2";
const CODE: &str = "DEPLOY_RESTORE";

/// Strict validation of an hourly app log filename: exact `app.YYYY-MM-DD-HH`
/// with a real calendar date (`YYYY` in `2000..=2999`) and hour `00..=23`.
/// Rejects `.tmp`, `.bak`, traversal, or garbage suffixes like `app.2zzzz`.
pub(super) fn is_app_log_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.len() != 17 || !name.starts_with(APP_LOG) {
        return false;
    }
    if bytes[8] != b'-' || bytes[11] != b'-' || bytes[14] != b'-' {
        return false;
    }
    let digit_span = |range: std::ops::Range<usize>| {
        bytes[range.clone()].iter().all(u8::is_ascii_digit) && name.get(range).is_some()
    };
    if !(digit_span(4..8) && digit_span(9..11) && digit_span(12..14) && digit_span(15..17)) {
        return false;
    }
    let (Ok(year), Ok(month), Ok(day), Ok(hour)) = (
        name[4..8].parse::<i32>(),
        name[9..11].parse::<u32>(),
        name[12..14].parse::<u32>(),
        name[15..17].parse::<u32>(),
    ) else {
        return false;
    };
    hour <= 23 && NaiveDate::from_ymd_opt(year, month, day).is_some()
}

/// Print a result line and keep it.
pub(super) fn say(root: &Path, message: &str) {
    eprintln!("{message}");
    record(root, message);
}

/// The names carry the hour, so the last one in order is the newest.
fn newest_app_log(root: &Path) -> Option<PathBuf> {
    fs::read_dir(root.join(LOGS))
        .ok()?
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| is_app_log_name(name))
        .max()
        .map(|name| root.join(LOGS).join(name))
}

/// The shape of the app log's own lines (code under `fields`, IST time).
fn line(message: &str) -> String {
    let now = Utc::now();
    let timestamp = match FixedOffset::east_opt(IST_UTC_OFFSET_SECONDS) {
        Some(ist) => now
            .with_timezone(&ist)
            .to_rfc3339_opts(SecondsFormat::Micros, false),
        None => now.to_rfc3339_opts(SecondsFormat::Micros, false),
    };
    let mut text = serde_json::json!({
        "timestamp": timestamp,
        "level": "WARN",
        "fields": { "code": CODE, "message": message },
        "target": "deploy_restore",
    })
    .to_string();
    text.push('\n');
    text
}

/// Append one line; `false` when it could not be kept.
pub(super) fn record(root: &Path, message: &str) -> bool {
    let Some(path) = newest_app_log(root) else {
        return false;
    };
    // This runs as root in a folder the app user owns: only a plain file with
    // one name, and only the one just checked.
    let Ok(Some(seen)) = checked_metadata(&path) else {
        return false;
    };
    if !seen.is_file() || seen.nlink() != 1 {
        return false;
    }
    let Ok(mut log) = OpenOptions::new()
        .append(true)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open(&path)
    else {
        return false;
    };
    log.metadata().is_ok_and(|now| {
        now.is_file() && now.nlink() == 1 && (now.dev(), now.ino()) == (seen.dev(), seen.ino())
    }) && log.write_all(line(message).as_bytes()).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    fn root() -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "tickvault-restore-log-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(root.join(LOGS)).unwrap();
        root
    }

    #[test]
    fn test_regression_say_and_record_append_to_the_newest_app_log() {
        let root = root();
        let logs = root.join(LOGS);
        for name in ["app.2026-12-24-15", "app.2026-12-24-16"] {
            fs::write(logs.join(name), "{\"level\":\"INFO\"}\n").unwrap();
        }
        // Newer by name, but not files the shipper reads as the app log.
        for name in ["errors.jsonl.2026-12-24-17", "app.log"] {
            fs::write(logs.join(name), "").unwrap();
        }
        say(&root, "DEPLOY_RESTORE: the restored build is \"running\"");
        assert!(record(&root, "second"));
        let read = |name: &str| fs::read_to_string(logs.join(name)).unwrap();
        assert_eq!(read("app.2026-12-24-15").lines().count(), 1);
        assert_eq!(read("errors.jsonl.2026-12-24-17"), "");
        let kept = read("app.2026-12-24-16");
        let lines: Vec<&str> = kept.lines().collect();
        assert_eq!(lines.len(), 3, "{kept}");
        let first: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(first["fields"]["code"], CODE);
        assert_eq!(first["level"], "WARN", "an ERROR line would be a page");
        assert_eq!(
            first["fields"]["message"],
            "DEPLOY_RESTORE: the restored build is \"running\""
        );
        assert!(first["timestamp"].as_str().unwrap().ends_with("+05:30"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn test_record_creates_nothing_and_follows_no_link() {
        let root = root();
        let logs = root.join(LOGS);
        assert!(!record(&root, "no log yet"));
        assert_eq!(fs::read_dir(&logs).unwrap().count(), 0);
        let outside = root.join("outside");
        fs::write(&outside, "kept").unwrap();
        std::os::unix::fs::symlink(&outside, logs.join("app.2026-12-24-16")).unwrap();
        assert!(!record(&root, "through a symlink"));
        fs::remove_file(logs.join("app.2026-12-24-16")).unwrap();
        fs::hard_link(&outside, logs.join("app.2026-12-24-16")).unwrap();
        assert!(!record(&root, "through a second name"));
        assert_eq!(fs::read_to_string(&outside).unwrap(), "kept");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn test_the_log_names_are_the_ones_the_app_writes() {
        use tickvault_app::observability::{APP_LOG_PREFIX, MACHINE_LOGS_DIR};
        assert_eq!(LOGS, format!("opt/tickvault/{MACHINE_LOGS_DIR}"));
        assert_eq!(APP_LOG, format!("{APP_LOG_PREFIX}.2"));
    }

    #[test]
    fn test_wave45_is_app_log_name_rejects_malformed_and_suffix_names() {
        for good in [
            "app.2026-12-24-00",
            "app.2026-02-28-23",
            "app.2024-02-29-12",
        ] {
            assert!(is_app_log_name(good), "{good} must be accepted");
        }
        for bad in [
            "app.2026-12-24-16.tmp",
            "app.2026-12-24-16.bak",
            "app.2026-12-24-24",
            "app.2026-02-29-10",
            "app.2026-13-01-00",
            "app.2026-12-32-00",
            "app.2999-99-99-99",
            "app.2zzzz",
            "app.1999-12-24-10",
            "app.2026_12_24_10",
            "../app.2026-12-24-10",
            "app.2026-12-24-1",
        ] {
            assert!(!is_app_log_name(bad), "{bad} must be rejected");
        }

        // A lexicographically greater decoy file cannot hijack newest_app_log.
        let root = root();
        let logs = root.join(LOGS);
        fs::write(logs.join("app.2026-12-24-16"), "").unwrap();
        fs::write(logs.join("app.2026-12-24-16.tmp"), "").unwrap();
        fs::write(logs.join("app.2zzzz"), "").unwrap();
        fs::write(logs.join("app.2999-99-99-99"), "").unwrap();
        assert_eq!(newest_app_log(&root), Some(logs.join("app.2026-12-24-16")));
        fs::remove_dir_all(root).unwrap();
    }
}
