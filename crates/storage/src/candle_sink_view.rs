//! What the QuestDB watcher last said about the CANDLE tables alone.
//!
//! `AppliedWatermark::is_sink_suspect` answers for every table at once: one
//! lagging `market_depth_book` made it true, and the candle writer then held
//! every candle back although the candle tables were healthy. The candle
//! writer and the candle spill replay read this view instead: the same
//! suspicion flag, episode count and clean-probe count, judged on the
//! `candles_*` tables only. A caller that reports no separate candle verdict
//! reports the whole-database one, so the view is never cleaner than what was
//! measured.
//!
//! Written by the watcher task once per probe; read by the seal writer task a
//! few times per cycle. Atomics only, no lock, no allocation, O(1). Plain
//! `std` atomics on purpose: the loom models check the watermark's own state,
//! which this never feeds.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::wal_applied_watermark::ProbeVerdict;

/// The live view. One writer (the watcher task).
#[derive(Debug)]
pub(crate) struct CandleSinkView {
    suspect: AtomicBool,
    /// The latest episode has only ever seen apply lag.
    lag_only: AtomicBool,
    /// Suspicion episodes so far, one per transition into suspicion.
    episodes: AtomicU64,
    /// Monotonic count of episodes that entered or escalated to non-lag
    /// (`Unsafe`: suspended, unreadable, or blind probe). Checked across a
    /// flush so a mid-flush `Unsafe -> Clean -> LagOnly` sequence cannot look
    /// lag-only to the seal writer.
    unsafe_episodes: AtomicU64,
    clean_probes: AtomicU64,
}

/// One read of [`CandleSinkView`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CandleSinkReading {
    /// A candle table is suspended, lagging, or could not be read.
    pub(crate) suspect: bool,
    /// The latest episode (open or closed) has only ever seen apply lag: rows
    /// QuestDB accepted are in its own log, not lost.
    pub(crate) lag_only: bool,
    pub(crate) episodes: u64,
    pub(crate) unsafe_episodes: u64,
    pub(crate) clean_probes: u64,
}

impl CandleSinkView {
    pub(crate) const fn new() -> Self {
        Self {
            suspect: AtomicBool::new(false),
            lag_only: AtomicBool::new(false),
            episodes: AtomicU64::new(0),
            unsafe_episodes: AtomicU64::new(0),
            clean_probes: AtomicU64::new(0),
        }
    }

    /// One probe's verdict on the candle tables. O(1).
    pub(crate) fn note(&self, verdict: ProbeVerdict) {
        if verdict == ProbeVerdict::Clean {
            self.suspect.store(false, Ordering::Release);
            self.clean_probes.fetch_add(1, Ordering::AcqRel);
            return;
        }
        let lag = verdict == ProbeVerdict::LagOnly;
        if self.suspect.load(Ordering::Acquire) {
            if !lag && self.lag_only.swap(false, Ordering::AcqRel) {
                self.unsafe_episodes.fetch_add(1, Ordering::AcqRel);
            }
            return;
        }
        self.lag_only.store(lag, Ordering::Release);
        self.suspect.store(true, Ordering::Release);
        if !lag {
            self.unsafe_episodes.fetch_add(1, Ordering::AcqRel);
        }
        self.episodes.fetch_add(1, Ordering::AcqRel);
    }

    /// The view now. A read that a transition crossed reports suspect. O(1).
    pub(crate) fn read(&self) -> CandleSinkReading {
        let episodes_before = self.episodes.load(Ordering::Acquire);
        let unsafe_before = self.unsafe_episodes.load(Ordering::Acquire);
        let clean_probes = self.clean_probes.load(Ordering::Acquire);
        let suspect = self.suspect.load(Ordering::Acquire);
        let lag_only = self.lag_only.load(Ordering::Acquire);
        let unsafe_episodes = self.unsafe_episodes.load(Ordering::Acquire);
        let episodes = self.episodes.load(Ordering::Acquire);
        let crossed = episodes != episodes_before || unsafe_episodes != unsafe_before;
        CandleSinkReading {
            suspect: suspect || crossed,
            // What was read may belong to the episode before: assume the worse.
            lag_only: lag_only && !crossed,
            episodes,
            unsafe_episodes,
            clean_probes,
        }
    }
}

/// How long a failed send keeps the rest of its episode on the disk before one
/// more is tried. A send to a frozen database costs the writer up to four tries
/// of 5 s; a table can stay suspended for hours, and one failed send must not
/// keep every other candle table waiting for all of it.
const CANDLE_SEND_RETRY_SECS: i64 = 300;

/// What the live candle writer already did in the current episode. Owned by
/// the absorption pipeline, touched by the seal writer task only.
#[derive(Debug, Default)]
pub(crate) struct CandleEpisodeNotes {
    /// The episode of the last failed flush, and its wall-clock second.
    flush_failed_in: Option<(u64, i64)>,
    logged_in: Option<u64>,
}

impl CandleEpisodeNotes {
    pub(crate) fn note_flush_failed(&mut self, episode: u64, now_unix_secs: i64) {
        self.flush_failed_in = Some((episode, now_unix_secs));
    }

    /// Whether a flush failed in `episode` less than [`CANDLE_SEND_RETRY_SECS`]
    /// ago. A clock stepped back past it reads as no.
    pub(crate) fn flush_failed(&self, episode: u64, now_unix_secs: i64) -> bool {
        self.flush_failed_in.is_some_and(|(failed_in, at)| {
            failed_in == episode
                && (0..CANDLE_SEND_RETRY_SECS).contains(&now_unix_secs.saturating_sub(at))
        })
    }

    /// `true` on the first call for `episode` only.
    pub(crate) fn first_log(&mut self, episode: u64) -> bool {
        self.logged_in.replace(episode) != Some(episode)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_note_and_read_count_episodes_and_clean_probes() {
        let view = CandleSinkView::new();
        assert_eq!(view.read(), CandleSinkReading::default());
        view.note(ProbeVerdict::Clean);
        view.note(ProbeVerdict::LagOnly);
        view.note(ProbeVerdict::LagOnly);
        let lagging = view.read();
        assert!(lagging.suspect && lagging.lag_only);
        assert_eq!((lagging.episodes, lagging.clean_probes), (1, 1));
        // One worse probe and the episode is no longer a mere lag.
        view.note(ProbeVerdict::Unsafe);
        view.note(ProbeVerdict::LagOnly);
        assert!(!view.read().lag_only);
        view.note(ProbeVerdict::Clean);
        let clean = view.read();
        assert!(!clean.suspect);
        assert_eq!((clean.episodes, clean.clean_probes), (1, 2));
    }

    #[test]
    fn test_note_flush_failed_and_first_log_are_per_episode() {
        let mut notes = CandleEpisodeNotes::default();
        assert!(!notes.flush_failed(1, 100));
        notes.note_flush_failed(1, 100);
        assert!(notes.flush_failed(1, 100) && !notes.flush_failed(2, 100));
        let retry_at = 100 + CANDLE_SEND_RETRY_SECS;
        assert!(notes.flush_failed(1, retry_at - 1));
        assert!(!notes.flush_failed(1, retry_at), "one more send is due");
        assert!(!notes.flush_failed(1, 99), "the clock went back");
        assert!(notes.first_log(1));
        assert!(!notes.first_log(1));
        assert!(notes.first_log(2));
    }

    #[test]
    fn test_wave42_candle_sink_view_unsafe_episodes_and_copy_decisions_holes() {
        use crate::copy_decisions::{
            CopyVerdict, DayDecisions, Hole, list_local_files, write_hole_and_verdict_for_test,
        };

        // 1. M1: CandleSinkView monotonic `unsafe_episodes` catches BOTH
        //    (a) LagOnly -> Unsafe escalation within one episode, AND
        //    (b) Clean -> Unsafe -> Clean -> LagOnly across a flush window!
        let view = CandleSinkView::new();
        let before = view.read();
        assert_eq!((before.episodes, before.unsafe_episodes), (0, 0));

        // Transition: Clean -> Unsafe -> Clean -> LagOnly while a flush is in flight.
        view.note(ProbeVerdict::Unsafe);
        let during_unsafe = view.read();
        assert!(during_unsafe.suspect && !during_unsafe.lag_only);
        assert_eq!(
            (during_unsafe.episodes, during_unsafe.unsafe_episodes),
            (1, 1)
        );
        view.note(ProbeVerdict::Clean);
        view.note(ProbeVerdict::LagOnly);
        let after = view.read();
        assert!(after.suspect && after.lag_only);
        assert_eq!((after.episodes, after.unsafe_episodes), (2, 1));

        // Without unsafe_episodes, `after.lag_only && (before.lag_only || !before.suspect)`
        // would falsely evaluate to `true` even though an Unsafe episode ran mid-flush!
        let seal_lag_only = after.lag_only
            && (before.lag_only || !before.suspect)
            && after.unsafe_episodes == before.unsafe_episodes;
        assert!(
            !seal_lag_only,
            "mid-flush Unsafe -> Clean -> LagOnly must NOT classify as lag_only"
        );

        // Escalation within a LagOnly episode bumps unsafe_episodes exactly once.
        let before_esc = view.read();
        assert_eq!(before_esc.unsafe_episodes, 1);
        view.note(ProbeVerdict::Unsafe);
        assert_eq!(view.read().unsafe_episodes, 2);
        view.note(ProbeVerdict::Unsafe);
        assert_eq!(
            view.read().unsafe_episodes,
            2,
            "repeated Unsafe in same episode must not double-count"
        );

        // Pure LagOnly episode leaves unsafe_episodes unchanged -> lag_only stays true.
        view.note(ProbeVerdict::Clean);
        let clean_before = view.read();
        view.note(ProbeVerdict::LagOnly);
        let lag_after = view.read();
        assert_eq!(lag_after.unsafe_episodes, clean_before.unsafe_episodes);
        assert!(
            lag_after.lag_only
                && (clean_before.lag_only || !clean_before.suspect)
                && lag_after.unsafe_episodes == clean_before.unsafe_episodes
        );

        // 2. M7: DayDecisions::read_local decodes overlapping KIND_HOLE blocks,
        //    filters out non-overlapping holes, preserves verdicts, and detects torn files.
        let dir = crate::audit_spill::test_support::TestDir::new();
        // 2026-12-28 10:00:00 IST in UTC nanos.
        let seq0: u64 = 1_798_432_200_000_000_000;
        let overlapping_hole = Hole {
            low_seq: seq0 + 10,
            high_seq: seq0 + 20,
            words: 11,
        };
        let far_hole = Hole {
            low_seq: seq0 + 500,
            high_seq: seq0 + 600,
            words: 101,
        };
        // First write creates the day file with a verdict + overlapping hole.
        write_hole_and_verdict_for_test(dir.path(), &[seq0 + 1], Some(overlapping_hole));
        // Second write reopens the SAME file via streaming `file_is_intact` and appends a far hole.
        write_hole_and_verdict_for_test(dir.path(), &[seq0 + 2], Some(far_hole));

        let files = list_local_files(dir.path()).expect("list");
        assert_eq!(
            files.len(),
            1,
            "second write must reopen the intact file via streaming BufReader check"
        );

        let local = DayDecisions::read_local(dir.path(), seq0, seq0 + 50).expect("read_local");
        assert_eq!(local.torn_files, 0);
        assert_eq!(local.verdict(seq0 + 1), CopyVerdict::Kept);
        assert_eq!(local.verdict(seq0 + 2), CopyVerdict::Kept);
        assert_eq!(
            local.holes,
            vec![overlapping_hole],
            "read_local must decode overlapping KIND_HOLE and ignore non-overlapping holes"
        );

        // Corrupt trailing bytes: open_day's streaming `file_is_intact` detects the
        // torn tail and rolls to a new part file instead of appending onto garbage.
        {
            use std::io::Write as _;
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&files[0].1)
                .expect("open");
            f.write_all(&[0xFF, 0x01, 0x02]).expect("corrupt tail");
        }
        write_hole_and_verdict_for_test(dir.path(), &[seq0 + 3], None);
        let files_after = list_local_files(dir.path()).expect("list after torn");
        assert_eq!(
            files_after.len(),
            2,
            "streaming file_is_intact must roll to next part name when tail is torn"
        );
        let local_after =
            DayDecisions::read_local(dir.path(), seq0, seq0 + 50).expect("read_local after");
        assert_eq!(local_after.torn_files, 1);
        assert_eq!(local_after.verdict(seq0 + 3), CopyVerdict::Kept);
    }
}
