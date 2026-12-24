//! When the raw message log last reached the disk, for the health page.
//!
//! The log's sync thread counted its good syncs but kept no time, so nobody
//! could see how old the last good one is. One relaxed store per good sync
//! (about one a second, on the sync thread, never per message) and one load
//! per page refresh. RAM only: a restart starts at "none yet".

use std::sync::atomic::{AtomicI64, Ordering};

/// Unix seconds of the last good sync; 0 until the first one.
static LAST_GOOD_SYNC_UNIX_SECS: AtomicI64 = AtomicI64::new(0);

/// Records a good sync that just finished.
pub(crate) fn note_good_sync() {
    LAST_GOOD_SYNC_UNIX_SECS.store(chrono::Utc::now().timestamp(), Ordering::Relaxed);
}

/// Unix seconds of this process's last good sync of the raw message log, or
/// `None` when there has been none.
#[must_use]
pub fn last_good_wal_sync_unix_secs() -> Option<i64> {
    let at = LAST_GOOD_SYNC_UNIX_SECS.load(Ordering::Relaxed);
    (at > 0).then_some(at)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_last_good_wal_sync_unix_secs_reads_back_the_noted_sync() {
        let before = chrono::Utc::now().timestamp();
        note_good_sync();
        let at = last_good_wal_sync_unix_secs().expect("a sync was noted");
        assert!((before..=before + 60).contains(&at), "{at} vs {before}");
    }

    /// The note sits on the good arm of the one function every log sync
    /// reports through, so a failed sync never moves it.
    #[test]
    fn test_note_good_sync_is_called_only_for_a_good_sync() {
        let src = include_str!("ws_frame_spill.rs");
        let body = src
            .split_once("fn record_sync_result(")
            .expect("record_sync_result exists")
            .1;
        let (good, _) = body.split_once("Err(err) =>").expect("error arm");
        assert!(good.contains("crate::wal_sync_health::note_good_sync();"));
        assert_eq!(src.matches("note_good_sync()").count(), 1);
    }
}
