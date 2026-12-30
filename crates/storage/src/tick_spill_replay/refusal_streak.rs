//! The whole-file refusal streak of the text spill replay, kept across rounds
//! (2026-12-24).
//!
//! Three files in a row refused with the same status mean QuestDB is refusing
//! the TABLE, not three bad files (audit K1), so the round stops. The streak
//! used to live inside one round: the next round, 300 s later, started at zero
//! and set three more files aside, until the whole backlog sat in quarantine.
//! It now lives for the process, as the audit spill drain's and the held
//! `cas_snapshots` replay's already do. While it stands, no file of that group
//! is set aside: each round re-sends the group's first file, and one file past
//! it, and leaves the rest waiting. The first file QuestDB takes rows from
//! ends the streak and the backlog drains.
//!
//! One streak per folder AND per file group (`ticks`, `held-tick_quotes`,
//! `depth`, ...), so a refused table neither blocks another table's files nor
//! has its streak ended by them.
//!
//! Honest limits: the streak is in memory, so a restarted process sets up to
//! three more files aside; and a group whose first two waiting files are both
//! bad on their own (not the table) waits until a restart (the audit drain
//! moves its probe on one file a round instead).
//!
//! Cold: the replay task only. SPACE: one entry per group that is currently
//! being refused.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};

use super::{DeferredQuarantineReason, QuarantineStreak, ack_stamps};

/// A spill folder and the file group inside it.
type GroupKey = (PathBuf, String);

static GROUP_STREAKS: LazyLock<Mutex<HashMap<GroupKey, QuarantineStreak>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn streaks() -> MutexGuard<'static, HashMap<GroupKey, QuarantineStreak>> {
    GROUP_STREAKS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The group in a spill file name: `ticks-dhan-<hour>.ilp` is `ticks`,
/// `held-tick_quotes-dhan-<hour>.ilp` is `held-tick_quotes`. A name with no
/// dash is a group of its own.
fn group_name(path: &Path) -> &str {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let mut dashes = name.match_indices('-').map(|(at, _)| at);
    let end = if name.starts_with("held-") {
        dashes.nth(1)
    } else {
        dashes.next()
    };
    end.and_then(|at| name.get(..at)).unwrap_or(name)
}

fn group_of(path: &Path) -> GroupKey {
    (
        path.parent().map(Path::to_path_buf).unwrap_or_default(),
        group_name(path).to_owned(),
    )
}

/// Records one file of `path`'s group quarantined for `status`. Returns
/// whether the round must stop, and the files in the streak.
pub(super) fn record(path: &Path, status: u16) -> (bool, u32) {
    let mut guard = streaks();
    let streak = guard.entry(group_of(path)).or_default();
    let tripped = streak.record(status);
    (tripped, streak.count())
}

/// True while `path`'s group has been stopped by refusals with `status`: its
/// files are then kept in place, never set aside.
pub(super) fn stopped_for(path: &Path, status: u16) -> bool {
    streaks()
        .get(&group_of(path))
        .is_some_and(|streak| streak.stopped_for(status))
}

/// QuestDB took rows from a file of `path`'s group: the streak ends, and a
/// set-aside still waiting to run for that refusal is dropped, so the file is
/// sent again instead.
pub(super) fn reset(path: &Path) {
    let key = group_of(path);
    let Some(ended) = streaks().remove(&key) else {
        return;
    };
    let Ok(mut stamps) = ack_stamps().lock() else {
        return;
    };
    for (file, state) in stamps.iter_mut() {
        if let Some(pending) = state.pending_quarantine
            && let DeferredQuarantineReason::Refused { status } = pending.reason
            && ended.stopped_for(status)
            && group_of(file) == key
        {
            state.uncredited_landed_bytes = state
                .uncredited_landed_bytes
                .saturating_add(pending.landed_this_round);
            state.pending_quarantine = None;
        }
    }
}

/// Which stopped groups this round has already sent a file for.
#[derive(Debug, Default)]
pub(super) struct RoundPauses {
    probed: Vec<GroupKey>,
    paused: Vec<GroupKey>,
}

impl RoundPauses {
    /// The group's first file and one past it were both refused this round:
    /// the rest of the group waits for the next round.
    pub(super) fn is_paused(&self, path: &Path) -> bool {
        !self.paused.is_empty() && self.paused.contains(&group_of(path))
    }

    /// Notes a refused file kept in place. Returns `true` for the group's
    /// first one this round (the one worth a log line).
    pub(super) fn note_kept(&mut self, path: &Path) -> bool {
        let key = group_of(path);
        if self.probed.contains(&key) {
            self.paused.push(key);
            return false;
        }
        self.probed.push(key);
        true
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::super::tests::{spawn_flip_server, test_spill_view};
    use super::super::{
        FileAckState, PendingQuarantine, QUARANTINE_DIR, SpillReplayOutcome, replay_spill_dir,
    };
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("tv-refusal-streak-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    async fn round(dir: &Path, url: &str, client: &reqwest::Client) -> SpillReplayOutcome {
        replay_spill_dir(dir, url, client, &test_spill_view()).await
    }

    fn quarantined(dir: &Path) -> usize {
        std::fs::read_dir(dir.join(QUARANTINE_DIR)).map_or(0, Iterator::count)
    }

    #[test]
    fn test_group_name_splits_by_table_and_keeps_an_odd_name_whole() {
        for (name, group) in [
            ("ticks-dhan-497756.ilp", "ticks"),
            ("depth-dhan-497756.ilp", "depth"),
            ("held-tick_quotes-dhan-497756.ilp", "held-tick_quotes"),
            ("held-tick_quotes-replay-dhan-1.ilp", "held-tick_quotes"),
            ("held-odd.ilp", "held-odd.ilp"),
            ("plain.ilp", "plain.ilp"),
            ("", ""),
        ] {
            assert_eq!(group_name(Path::new(name)), group, "{name}");
        }
    }

    #[test]
    fn test_streak_is_per_folder_and_per_group_and_reset_ends_only_its_own() {
        let ticks = Path::new("/refusal-unit/a/ticks-dhan-1.ilp");
        let quotes = Path::new("/refusal-unit/a/held-tick_quotes-dhan-1.ilp");
        let other_dir = Path::new("/refusal-unit/b/ticks-dhan-1.ilp");
        assert_eq!(record(ticks, 400), (false, 1));
        assert_eq!(record(ticks, 400), (false, 2));
        assert_eq!(record(quotes, 400), (false, 1));
        assert_eq!(record(other_dir, 400), (false, 1));
        assert_eq!(record(ticks, 400), (true, 3));
        assert!(stopped_for(ticks, 400));
        assert!(!stopped_for(ticks, 422), "another status is judged anew");
        assert!(!stopped_for(quotes, 400));
        assert!(!stopped_for(other_dir, 400));
        reset(quotes);
        assert!(stopped_for(ticks, 400), "another group cannot end it");
        reset(ticks);
        assert!(!stopped_for(ticks, 400));
        reset(other_dir);
    }

    #[test]
    fn test_round_pauses_after_the_first_file_and_one_past_it() {
        let mut pauses = RoundPauses::default();
        let one = Path::new("/refusal-pause/ticks-dhan-1.ilp");
        let quotes = Path::new("/refusal-pause/held-tick_quotes-dhan-1.ilp");
        assert!(!pauses.is_paused(one));
        assert!(pauses.note_kept(one), "the first kept file is logged");
        assert!(!pauses.is_paused(one), "one more file is sent");
        assert!(!pauses.note_kept(one));
        assert!(pauses.is_paused(one));
        assert!(!pauses.is_paused(quotes));
    }

    /// Wave 56 P1 accounting fix: when a non-CAS refusal streak resets while a
    /// file in that group has a deferred quarantine with `landed_this_round > 0`,
    /// `reset` must carry those already-accepted bytes into
    /// `uncredited_landed_bytes` before clearing `pending_quarantine`.
    #[test]
    fn test_reset_carries_pending_quarantine_landed_bytes_into_uncredited_landed_bytes() {
        let dir = PathBuf::from(format!("/refusal-unit-carry-{}", std::process::id()));
        let file = dir.join("ticks-dhan-1.ilp");
        let other_group = dir.join("depth-dhan-1.ilp");

        assert_eq!(record(&file, 400), (false, 1));
        assert_eq!(record(&file, 400), (false, 2));
        assert_eq!(record(&file, 400), (true, 3));
        assert!(stopped_for(&file, 400));

        {
            let mut stamps = ack_stamps().lock().expect("ack_stamps lock");
            stamps.insert(
                file.clone(),
                FileAckState {
                    uncredited_landed_bytes: 500,
                    pending_quarantine: Some(PendingQuarantine {
                        reason: DeferredQuarantineReason::Refused { status: 400 },
                        resume_from: 1024,
                        accepted_this_round: 1024,
                        landed_this_round: 768,
                        file_len_at_start: 2048,
                    }),
                    ..FileAckState::default()
                },
            );
            stamps.insert(
                other_group.clone(),
                FileAckState {
                    uncredited_landed_bytes: 0,
                    pending_quarantine: Some(PendingQuarantine {
                        reason: DeferredQuarantineReason::Refused { status: 400 },
                        resume_from: 512,
                        accepted_this_round: 512,
                        landed_this_round: 333,
                        file_len_at_start: 1024,
                    }),
                    ..FileAckState::default()
                },
            );
        }

        reset(&file);
        assert!(!stopped_for(&file, 400));

        let (file_state, other_state) = {
            let mut stamps = ack_stamps().lock().expect("ack_stamps lock");
            (stamps.remove(&file), stamps.remove(&other_group))
        };

        let file_state = file_state.expect("file ack state must remain after reset");
        assert!(
            file_state.pending_quarantine.is_none(),
            "reset must clear pending_quarantine for the stopped group"
        );
        assert_eq!(
            file_state.uncredited_landed_bytes, 1268,
            "reset must carry pending.landed_this_round (768) into uncredited_landed_bytes (500)"
        );

        let other_state = other_state.expect("other group ack state must remain after reset");
        assert!(
            other_state.pending_quarantine.is_some(),
            "reset on ticks must leave another group's pending_quarantine untouched"
        );
        assert_eq!(other_state.uncredited_landed_bytes, 0);
    }

    /// The defect: the streak started at zero every round, so a table-wide
    /// refusal set three more files aside every 300 s. On the old code round
    /// 2 quarantines files 4 to 6 and round 3 the last one.
    #[tokio::test]
    async fn test_regression_a_table_wide_refusal_never_sets_aside_more_than_three_files() {
        let dir = temp_dir("rounds");
        for n in 1..=7 {
            std::fs::write(
                dir.join(format!("ticks-dhan-{n}.ilp")),
                format!("ticks,flip=1 security_id={n}i {n}\n"),
            )
            .expect("write");
        }
        // Another table's file, which QuestDB still takes.
        std::fs::write(
            dir.join("held-tick_quotes-dhan-1.ilp"),
            b"tick_quotes security_id=1i 1\n",
        )
        .expect("write");
        let refuse = Arc::new(AtomicBool::new(true));
        let (url, server) = spawn_flip_server(Arc::clone(&refuse)).await;
        let client = crate::http_client::build_probe_client(5).expect("client");

        let first = round(&dir, &url, &client).await;
        assert_eq!(first.files_quarantined, 3);
        assert_eq!(first.files_failed, 1, "the round that trips still stops");

        let second = round(&dir, &url, &client).await;
        assert_eq!(second.files_quarantined, 0, "the streak outlives the round");
        assert_eq!(second.files_kept_refused, 4);
        assert_eq!(
            second.files_replayed, 1,
            "a refused table does not block another table's file"
        );
        // The other table's rows landing did not end this table's streak.
        let third = round(&dir, &url, &client).await;
        assert_eq!(third.files_quarantined, 0);
        assert_eq!(third.files_kept_refused, 4);
        assert_eq!(quarantined(&dir), 3);
        for n in 4..=7 {
            assert_eq!(
                std::fs::read_to_string(dir.join(format!("ticks-dhan-{n}.ilp"))).expect("read"),
                format!("ticks,flip=1 security_id={n}i {n}\n"),
                "file {n} waits, byte for byte"
            );
        }

        // The table is fixed: every waiting file is replayed.
        refuse.store(false, Ordering::SeqCst);
        let fixed = round(&dir, &url, &client).await;
        server.abort();
        assert_eq!(fixed.files_replayed, 4);
        assert_eq!(fixed.files_kept_refused, 0);
        assert_eq!(quarantined(&dir), 3);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
