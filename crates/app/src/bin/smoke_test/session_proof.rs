//! Which build ran a whole market session, from the app's own hourly log.
//!
//! Every process says `tickvault starting` with its exact build once its log
//! is on. A build is proven here when one process of it was already up at
//! 09:15 on the newest weekday that has session lines, no other process
//! started before the 15:45 close, and that process still logged after it.
//! Any doubt (an unreadable, odd or huge file, no time left) is "not proven".
//!
//! Honest limits: a weekday on which the server ran through a market holiday
//! counts as a session, and a Muhurat session does not. Cold path, once per
//! deploy, O(bytes of the files read): normally one day of hourly files, never
//! more than [`MAX_FILES`], and nothing is opened after [`BUDGET`].
use super::super::deploy_backup::checked_metadata;
use super::super::restore_log::{LOGS, is_app_log_name};
use chrono::{Datelike, NaiveDate, NaiveDateTime, Timelike, Weekday};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::time::{Duration, Instant};
use tickvault_common::constants::{IST_UTC_OFFSET_SECONDS_I64, TICK_PERSIST_END_SECS_OF_DAY_IST};

const STARTING: &str = "tickvault starting";
/// 09:15:00, the open.
const OPEN_SECS_OF_DAY: u32 = 33_300;
/// 15:45:00, the end of the session's last data.
const CLOSE_SECS_OF_DAY: u32 = TICK_PERSIST_END_SECS_OF_DAY_IST;
/// A process logs a few lines before its starting line. A line this close
/// before a start may be the new process's, so it proves nothing.
const NEXT_START_MARGIN_SECS: i64 = 300;
const MAX_FILES: usize = 48;
/// Far above a real hour (5 to 10 MB).
const MAX_FILE_BYTES: u64 = 128 * 1024 * 1024;
/// Upper bound on an installed app binary scanned by [`is_build`].
const MAX_BUILD_BYTES: u64 = 256 * 1024 * 1024;
/// The caller kills the whole snapshot step at 120 s.
const BUDGET: Duration = Duration::from_secs(20);

/// What one hourly file says. Times are IST.
#[derive(Default)]
struct Hour {
    /// When each process started, and its build.
    starts: Vec<(NaiveDateTime, String)>,
    /// The newest weekday with a line inside the session.
    session: Option<NaiveDate>,
    /// The first line at or after the close.
    after_close: Option<NaiveDateTime>,
}

/// The time of a line the app's own logger wrote; the restore tool also
/// appends to this file, without a thread id.
fn app_line_time(line: &str) -> Option<NaiveDateTime> {
    let rest = line.strip_prefix("{\"timestamp\":\"")?;
    if rest.get(26..33) != Some("+05:30\"") || !line.contains("\"threadId\"") {
        return None;
    }
    NaiveDateTime::parse_from_str(rest.get(..19)?, "%Y-%m-%dT%H:%M:%S").ok()
}

/// `None` when the file cannot be trusted to be complete.
fn read_hour(path: &Path) -> Option<Hour> {
    let metadata = checked_metadata(path).ok()??;
    if !metadata.is_file() || metadata.len() > MAX_FILE_BYTES {
        return None;
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open(path)
        .ok()?;
    let opened = file.metadata().ok()?;
    if !opened.is_file()
        || opened.len() > MAX_FILE_BYTES
        || (opened.dev(), opened.ino()) != (metadata.dev(), metadata.ino())
    {
        return None;
    }
    let mut reader = BufReader::new(file.take(MAX_FILE_BYTES.saturating_add(1)));
    let mut buf = Vec::new();
    let mut hour = Hour::default();
    loop {
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf).ok()?;
        if n == 0 {
            break;
        }
        if buf.last() == Some(&b'\n') {
            buf.pop();
        }
        let line = String::from_utf8_lossy(&buf);
        let Some(at) = app_line_time(&line) else {
            continue;
        };
        if line.contains(STARTING) {
            let value: serde_json::Value = serde_json::from_str(&line).ok()?;
            let fields = &value["fields"];
            if fields["message"] == STARTING {
                let build = fields["git_sha"].as_str().unwrap_or_default();
                hour.starts.push((at, build.to_string()));
            }
        }
        let secs = at.time().num_seconds_from_midnight();
        if secs >= CLOSE_SECS_OF_DAY {
            hour.after_close.get_or_insert(at);
        } else if secs >= OPEN_SECS_OF_DAY && !matches!(at.weekday(), Weekday::Sat | Weekday::Sun) {
            hour.session = Some(at.date());
        }
    }
    if reader.into_inner().limit() == 0 {
        return None;
    }
    Some(hour)
}

/// The build of the process that ran through the newest session, and when it
/// started (Unix seconds).
pub(super) fn newest_full_session(root: &Path) -> Option<(String, i64)> {
    full_session(root, false)
}

/// The same for the session day before the newest one: a session that is
/// crashing now must not hide the whole one the build ran the day before.
pub(super) fn full_session_before_newest(root: &Path) -> Option<(String, i64)> {
    full_session(root, true)
}

fn full_session(root: &Path, skip_newest: bool) -> Option<(String, i64)> {
    let logs = root.join(LOGS);
    // The names carry the hour, so the reverse order is newest first.
    let mut names: Vec<String> = fs::read_dir(&logs)
        .ok()?
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| is_app_log_name(name))
        .collect();
    names.sort_unstable_by(|a, b| b.cmp(a));
    let began = Instant::now();
    let mut starts: Vec<(NaiveDateTime, String)> = Vec::new();
    let (mut day, mut after_close) = (None, None);
    let mut skipped: Option<NaiveDate> = None;
    for name in names.iter().take(MAX_FILES) {
        if began.elapsed() >= BUDGET {
            return None;
        }
        let hour = read_hour(&logs.join(name))?;
        starts.extend(hour.starts);
        if day.is_none() {
            if skip_newest && skipped.is_none() {
                skipped = hour.session;
            }
            day = hour.session.filter(|at| skipped != Some(*at));
            after_close = hour.after_close.or(after_close);
        }
        let Some(day) = day else {
            continue;
        };
        let seen: NaiveDateTime = after_close.filter(|at: &NaiveDateTime| at.date() == day)?;
        let next = |at: &NaiveDateTime| (*at - seen).num_seconds();
        if starts
            .iter()
            .any(|(at, _)| (1..=NEXT_START_MARGIN_SECS).contains(&next(at)))
        {
            return None;
        }
        // Every newer file is already read, so the newest start up to that
        // line is the process that wrote it.
        let up = starts.iter().filter(|(at, _)| next(at) <= 0).max();
        if let Some((at, build)) = up {
            let open =
                day.and_hms_opt(0, 0, 0)? + chrono::TimeDelta::seconds(i64::from(OPEN_SECS_OF_DAY));
            return (*at <= open).then(|| {
                let unix = at.and_utc().timestamp() - IST_UTC_OFFSET_SECONDS_I64;
                (build.clone(), unix)
            });
        }
    }
    None
}

/// The file is that exact build: the app carries its own 40-character name.
pub(super) fn is_build(app: &Path, build: &str) -> bool {
    let needle = build.as_bytes();
    if needle.len() != 40
        || !needle
            .iter()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return false;
    }
    let Ok(Some(meta)) = checked_metadata(app) else {
        return false;
    };
    if !meta.is_file() || meta.len() > MAX_BUILD_BYTES {
        return false;
    }
    let Ok(file) = OpenOptions::new()
        .read(true)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open(app)
    else {
        return false;
    };
    if !file
        .metadata()
        .is_ok_and(|now| now.is_file() && (now.dev(), now.ino()) == (meta.dev(), meta.ino()))
    {
        return false;
    }
    let mut reader = file.take(MAX_BUILD_BYTES);
    let overlap = needle.len() - 1;
    let mut window = vec![0_u8; 64 * 1024 + overlap];
    let mut carry = 0_usize;
    loop {
        let Ok(n) = reader.read(&mut window[carry..]) else {
            return false;
        };
        if n == 0 {
            return false;
        }
        let filled = carry + n;
        if window[..filled].windows(needle.len()).any(|w| w == needle) {
            return true;
        }
        if filled > overlap {
            window.copy_within(filled - overlap..filled, 0);
            carry = overlap;
        } else {
            carry = filled;
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::fs::File;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);
    pub(in super::super) const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn line(at: &str, fields: serde_json::Value) -> String {
        format!(
            "{{\"timestamp\":\"{at}.000001+05:30\",\"level\":\"INFO\",\"fields\":{fields},\
             \"target\":\"x\",\"threadId\":\"ThreadId(1)\"}}\n"
        )
    }

    /// Writes app log lines, `(time, build that starts or "")`, into files
    /// named by the UTC hour, as the app does.
    pub(in super::super) fn write_log(root: &Path, lines: &[(&str, &str)]) {
        let logs = root.join(LOGS);
        fs::create_dir_all(&logs).unwrap();
        for (at, build) in lines {
            let time = NaiveDateTime::parse_from_str(at, "%Y-%m-%dT%H:%M:%S").unwrap();
            let utc = time - chrono::TimeDelta::seconds(IST_UTC_OFFSET_SECONDS_I64);
            let path = logs.join(format!("app.{}", utc.format("%Y-%m-%d-%H")));
            let mut text = fs::read_to_string(&path).unwrap_or_default();
            text.push_str(&if build.is_empty() {
                line(at, serde_json::json!({"message": "working"}))
            } else {
                line(
                    at,
                    serde_json::json!({"message": STARTING, "git_sha": build}),
                )
            });
            fs::write(path, text).unwrap();
        }
    }

    fn session(lines: &[(&str, &str)]) -> Option<(String, i64)> {
        both_sessions(lines).0
    }

    /// What the newest session day proves, and what the one before it does.
    fn both_sessions(lines: &[(&str, &str)]) -> (Option<(String, i64)>, Option<(String, i64)>) {
        let root = std::env::temp_dir().join(format!(
            "tickvault-session-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        write_log(&root, lines);
        let found = (
            newest_full_session(&root),
            full_session_before_newest(&root),
        );
        fs::remove_dir_all(root).unwrap();
        found
    }

    // 2026-12-28 is a Monday.
    const START: (&str, &str) = ("2026-12-28T08:32:00", A);
    const OPEN: (&str, &str) = ("2026-12-28T09:15:00", "");
    const LATE: (&str, &str) = ("2026-12-28T15:44:59", "");
    const AFTER: (&str, &str) = ("2026-12-28T15:46:00", "");

    #[test]
    fn test_newest_full_session_names_the_build_that_ran_it() {
        let ran = Some((A.to_string(), 1_798_426_920));
        assert_eq!(session(&[START, OPEN, LATE, AFTER]), ran);
        // Evening restarts, a weekend run and another build that has had no
        // session yet do not take it away.
        let evening = [
            START,
            OPEN,
            LATE,
            AFTER,
            ("2026-12-28T15:52:00", A),
            ("2026-12-28T18:54:30", B),
        ];
        assert_eq!(session(&evening), ran);
        let friday = [
            ("2026-12-25T08:31:00", A),
            ("2026-12-25T10:00:00", ""),
            ("2026-12-25T15:45:00", ""),
            ("2026-12-26T11:00:00", B),
            ("2026-12-26T11:30:00", ""),
        ];
        assert_eq!(session(&friday).unwrap().0, A);
    }

    #[test]
    fn test_newest_full_session_refuses_a_broken_or_short_one() {
        for (why, lines) in [
            ("nothing logged", vec![]),
            ("started after the open", {
                vec![("2026-12-28T09:15:01", A), LATE, AFTER]
            }),
            (
                "a restart inside the session",
                vec![START, OPEN, ("2026-12-28T11:00:00", A), LATE, AFTER],
            ),
            ("never seen after the close", vec![START, OPEN, LATE]),
            (
                "died at 11:00; the next start logs a line before its own",
                vec![
                    START,
                    ("2026-12-28T11:00:00", ""),
                    ("2026-12-28T15:53:01", ""),
                    ("2026-12-28T15:53:03", B),
                ],
            ),
            (
                "a good Monday, then a Tuesday that crashed",
                vec![
                    START,
                    OPEN,
                    LATE,
                    AFTER,
                    ("2026-12-29T08:31:00", A),
                    ("2026-12-29T10:00:00", ""),
                    ("2026-12-29T18:00:00", A),
                ],
            ),
            ("no start line kept", vec![OPEN, LATE, AFTER]),
        ] {
            assert_eq!(session(&lines), None, "{why}");
        }
    }

    /// A Tuesday that crashes must not hide the whole Monday before it, on
    /// that Tuesday or on the morning after it.
    #[test]
    fn test_full_session_before_newest_finds_the_whole_day_behind_a_broken_one() {
        let monday = [START, OPEN, LATE, AFTER];
        let ran = Some((A.to_string(), 1_798_426_920));
        assert_eq!(both_sessions(&monday), (ran.clone(), None));
        let mut lines = monday.to_vec();
        lines.extend([("2026-12-29T08:31:00", A), ("2026-12-29T10:00:00", "")]);
        assert_eq!(both_sessions(&lines), (None, ran.clone()));
        lines.extend([("2026-12-29T18:00:00", A), ("2026-12-30T08:31:00", A)]);
        assert_eq!(both_sessions(&lines), (None, ran));
        // Two broken days: nothing is proven any more.
        lines.push(("2026-12-30T10:00:00", ""));
        assert_eq!(both_sessions(&lines), (None, None));
    }

    #[test]
    fn test_newest_full_session_ignores_the_restore_tools_own_lines() {
        let root = std::env::temp_dir().join(format!("tickvault-tool-{}", std::process::id()));
        write_log(&root, &[START, OPEN, ("2026-12-28T15:35:00", "")]);
        let path = root.join(LOGS).join("app.2026-12-28-10");
        let mut text = fs::read_to_string(&path).unwrap();
        text.push_str(
            "{\"timestamp\":\"2026-12-28T16:00:00.000001+05:30\",\"level\":\"WARN\",\
             \"fields\":{\"code\":\"DEPLOY_RESTORE\"},\"target\":\"deploy_restore\"}\n",
        );
        fs::write(&path, &text).unwrap();
        assert_eq!(newest_full_session(&root), None);
        // The app's own line at the same time does prove it.
        write_log(&root, &[("2026-12-28T16:00:01", "")]);
        assert_eq!(newest_full_session(&root).unwrap().0, A);
        // A starting line that cannot be read may hide a restart.
        write_log(&root, &[("2026-12-28T16:00:02", "")]);
        let torn = fs::read_to_string(&path).unwrap().replacen(
            "\"message\":\"working\"},",
            "\"message\":\"tickvault starting\",",
            1,
        );
        fs::write(&path, torn).unwrap();
        assert_eq!(newest_full_session(&root), None);
        fs::remove_dir_all(root).unwrap();
    }

    /// The real starting line, through the app log's own format and clock.
    #[test]
    fn test_read_hour_reads_the_line_the_app_really_writes() {
        let path = std::env::temp_dir().join(format!("tickvault-line-{}", std::process::id()));
        let file = std::sync::Mutex::new(File::create(&path).unwrap());
        let subscriber = tracing_subscriber::fmt()
            .with_target(true)
            .with_thread_ids(true)
            .with_timer(tickvault_app::boot_helpers::IstTimer)
            .json()
            .with_writer(file)
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            tickvault_app::build_note::log_starting("config/base.toml", 9_091, false);
        });
        let hour = read_hour(&path).unwrap();
        assert_eq!(hour.starts.len(), 1);
        assert_eq!(
            hour.starts[0].1,
            tickvault_common::build_info::BUILD_GIT_SHA
        );
        fs::remove_file(path).unwrap();
        assert!(read_hour(&std::env::temp_dir()).is_none(), "not a file");
    }

    #[test]
    fn test_is_build_needs_the_exact_name_inside_the_file() {
        let path = std::env::temp_dir().join(format!("tickvault-build-{}", std::process::id()));
        fs::write(&path, format!("\0code{A}more")).unwrap();
        assert!(is_build(&path, A));
        assert!(!is_build(&path, B));
        for name in ["", "unknown", "code", &A.to_uppercase()] {
            assert!(!is_build(&path, name), "{name}");
        }
        fs::remove_file(path).unwrap();
        assert!(!is_build(Path::new("/nonexistent"), A));
    }

    #[test]
    fn test_wave45_session_proof_streaming_is_build_and_nofollow() {
        let dir =
            std::env::temp_dir().join(format!("tickvault-session-w45-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // SHA straddling the 64 KiB chunk boundary (bytes 65520..65560) must be found.
        let mut blob = vec![0_u8; 65_520];
        blob.extend_from_slice(A.as_bytes());
        blob.extend_from_slice(&[0_u8; 1024]);
        let bin = dir.join("tickvault");
        fs::write(&bin, &blob).unwrap();
        assert!(is_build(&bin, A));
        assert!(!is_build(&bin, B));

        // Symlinked binary and symlinked log file must both be refused.
        let link_bin = dir.join("tickvault-link");
        std::os::unix::fs::symlink(&bin, &link_bin).unwrap();
        assert!(!is_build(&link_bin, A));

        let real_log = dir.join("app.2026-12-28-10");
        fs::write(&real_log, "").unwrap();
        let link_log = dir.join("app.2026-12-28-11");
        std::os::unix::fs::symlink(&real_log, &link_log).unwrap();
        assert!(read_hour(&link_log).is_none());

        fs::remove_dir_all(&dir).unwrap();
    }
}
