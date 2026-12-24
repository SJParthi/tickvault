//! Removes old deployment snapshots. Cold path, once per deploy, after the new
//! snapshot is taken and its pointers are recorded.
//!
//! The snapshots `PREVIOUS` and `LAST_GOOD` name are never removed, nor are the
//! newest [`KEEP_NEWEST`]. Only folders named as `deploy_backup` names them are
//! looked at. If a pointer cannot be read, nothing is removed. At most
//! [`MAX_REMOVALS`] go per deploy, and none is started past [`STOP_AFTER`] of
//! the whole step, snapshot included: the caller kills the step at 120 s, which
//! would fail the deploy. A failure here never fails a deploy.
use super::deploy_backup::{BACKUPS, REFERENCES, git};
use super::deploy_restore::{LAST_GOOD, PREVIOUS};
use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::time::{Duration, Instant};

const KEEP_NEWEST: usize = 5;
const MAX_REMOVALS: usize = 20;
const STOP_AFTER_SECS: u64 = 60;
const STOP_AFTER: Duration = Duration::from_secs(STOP_AFTER_SECS);

/// The time in a snapshot's name (`deploy-<nanoseconds>-<process id>`).
fn taken_at(name: &str) -> Option<u128> {
    let (nanos, pid) = name.strip_prefix("deploy-")?.split_once('-')?;
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    if digits(nanos) && digits(pid) {
        nanos.parse().ok()
    } else {
        None
    }
}

/// Returns how many snapshots were removed. `step_began` is when the deploy's
/// snapshot step began.
pub(super) fn prune_old_snapshots(
    root: &Path,
    git_user: Option<&str>,
    step_began: Instant,
) -> usize {
    let (removed, problem) = prune(root, git_user, step_began);
    eprintln!("DEPLOY_PRUNE: {removed} old snapshot(s) removed");
    if let Some(problem) = problem {
        eprintln!("DEPLOY_PRUNE: stopped early, the deploy goes on: {problem}");
    }
    removed
}

fn prune(
    root: &Path,
    git_user: Option<&str>,
    step_began: Instant,
) -> (usize, Option<&'static str>) {
    let backups = root.join(BACKUPS);
    let Ok(previous) = fs::read_to_string(backups.join(PREVIOUS)) else {
        return (0, Some("the previous build's name is unreadable"));
    };
    let last_good = match fs::read_to_string(backups.join(LAST_GOOD)) {
        Ok(name) => Some(name),
        Err(err) if err.kind() == ErrorKind::NotFound => None,
        Err(_) => return (0, Some("the last good build's name is unreadable")),
    };
    let Ok(entries) = fs::read_dir(&backups) else {
        return (0, Some("the snapshot folder is unreadable"));
    };
    let mut snapshots: Vec<(u128, String)> = entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter_map(|name| Some((taken_at(&name)?, name)))
        .collect();
    snapshots.sort_unstable();
    snapshots.truncate(snapshots.len().saturating_sub(KEEP_NEWEST));
    snapshots.retain(|(_, name)| {
        name != previous.trim() && last_good.as_deref().is_none_or(|good| name != good.trim())
    });

    let repo = root.join("opt/tickvault/repo");
    let has_repo = repo.join(".git").is_dir();
    let mut removed = 0;
    for (_, name) in snapshots.iter().take(MAX_REMOVALS) {
        if step_began.elapsed() >= STOP_AFTER {
            return (removed, Some("out of time"));
        }
        // The reference first: a folder still here is found again next time.
        let reference = format!("{REFERENCES}{name}");
        if has_repo && git(&repo, git_user, &["update-ref", "-d", &reference]).is_err() {
            return (removed, Some("a source reference could not be removed"));
        }
        if fs::remove_dir_all(backups.join(name)).is_err() {
            return (removed, Some("a snapshot folder could not be removed"));
        }
        removed += 1;
    }
    (removed, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct Fixture(PathBuf);
    impl Fixture {
        /// Snapshots taken at 1, 2, … `count`, beside the restore tool.
        fn new(tag: &str, count: u32) -> Self {
            let root =
                std::env::temp_dir().join(format!("tickvault-prune-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            let fixture = Self(root);
            for n in 1..=count {
                let files = fixture.0.join(BACKUPS).join(name(n)).join("files");
                fs::create_dir_all(&files).unwrap();
                fs::write(files.join("app"), "build").unwrap();
            }
            fixture.write("restore", "tool");
            fixture
        }
        fn write(&self, file: &str, body: &str) {
            fs::write(self.0.join(BACKUPS).join(file), body).unwrap();
        }
        fn left(&self) -> Vec<u32> {
            (1..=99)
                .filter(|n| self.0.join(BACKUPS).join(name(*n)).is_dir())
                .collect()
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn name(n: u32) -> String {
        format!("deploy-{n}-77")
    }

    /// Regression (2026-12-24): nothing ever removed a snapshot. The two the
    /// restore needs stay however old they are.
    #[test]
    fn test_regression_prune_old_snapshots_keeps_the_named_two_and_the_newest_five() {
        let fixture = Fixture::new("keep", 12);
        fixture.write(PREVIOUS, &name(3));
        fixture.write(LAST_GOOD, &name(1));
        // Not named like a snapshot: never touched.
        fs::create_dir(fixture.0.join(BACKUPS).join("deploy-2-by-hand")).unwrap();
        assert_eq!(prune_old_snapshots(&fixture.0, None, Instant::now()), 5);
        assert_eq!(fixture.left(), [1, 3, 8, 9, 10, 11, 12]);
        assert!(fixture.0.join(BACKUPS).join("deploy-2-by-hand").is_dir());
        assert!(fixture.0.join(BACKUPS).join("restore").is_file());
        assert_eq!(prune_old_snapshots(&fixture.0, None, Instant::now()), 0);
    }

    #[test]
    fn a_large_pile_goes_over_several_deploys_oldest_first() {
        let fixture = Fixture::new("pile", 40);
        fixture.write(PREVIOUS, &name(40));
        assert_eq!(
            prune(&fixture.0, None, Instant::now()),
            (MAX_REMOVALS, None)
        );
        assert_eq!(fixture.left().first(), Some(&21));
        assert_eq!(prune(&fixture.0, None, Instant::now()), (15, None));
        assert_eq!(fixture.left(), [36, 37, 38, 39, 40]);
    }

    /// A slow snapshot leaves no time to remove anything: the deploy goes on.
    #[test]
    fn nothing_is_removed_once_the_step_ran_long() {
        let fixture = Fixture::new("late", 9);
        fixture.write(PREVIOUS, &name(9));
        let Some(long_ago) = Instant::now().checked_sub(STOP_AFTER) else {
            return; // a machine up for less than a minute
        };
        assert_eq!(prune(&fixture.0, None, long_ago).0, 0);
        assert_eq!(fixture.left().len(), 9);
    }

    #[test]
    fn an_unreadable_pointer_removes_nothing() {
        let fixture = Fixture::new("pointer", 9);
        assert_eq!(prune(&fixture.0, None, Instant::now()).0, 0, "no PREVIOUS");
        fixture.write(PREVIOUS, &name(9));
        fs::create_dir(fixture.0.join(BACKUPS).join(LAST_GOOD)).unwrap();
        assert_eq!(
            prune(&fixture.0, None, Instant::now()).0,
            0,
            "LAST_GOOD unreadable"
        );
        assert_eq!(fixture.left().len(), 9);
    }

    #[test]
    fn the_source_reference_goes_with_its_snapshot() {
        let fixture = Fixture::new("refs", 7);
        fixture.write(PREVIOUS, &name(7));
        let repo = fixture.0.join("opt/tickvault/repo");
        fs::create_dir_all(&repo).unwrap();
        git(&repo, None, &["init", "--quiet"]).unwrap();
        fs::write(repo.join("file"), "source").unwrap();
        let object = git(&repo, None, &["hash-object", "-w", "file"]).unwrap();
        let object = String::from_utf8(object).unwrap();
        let reference = |n| format!("refs/tickvault-deploy-backups/{}", name(n));
        for n in 1..=7 {
            git(&repo, None, &["update-ref", &reference(n), object.trim()]).unwrap();
        }
        assert_eq!(prune(&fixture.0, None, Instant::now()), (2, None));
        for n in 1..=7 {
            let found = git(&repo, None, &["rev-parse", "--verify", &reference(n)]);
            assert_eq!(found.is_ok(), n > 2, "reference {n}");
        }
    }
}
