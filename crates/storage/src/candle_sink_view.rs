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
    pub(crate) clean_probes: u64,
}

impl CandleSinkView {
    pub(crate) const fn new() -> Self {
        Self {
            suspect: AtomicBool::new(false),
            lag_only: AtomicBool::new(false),
            episodes: AtomicU64::new(0),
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
            if !lag {
                self.lag_only.store(false, Ordering::Release);
            }
            return;
        }
        self.lag_only.store(lag, Ordering::Release);
        self.suspect.store(true, Ordering::Release);
        self.episodes.fetch_add(1, Ordering::AcqRel);
    }

    /// The view now. A read that a transition crossed reports suspect. O(1).
    pub(crate) fn read(&self) -> CandleSinkReading {
        let episodes_before = self.episodes.load(Ordering::Acquire);
        let clean_probes = self.clean_probes.load(Ordering::Acquire);
        let suspect = self.suspect.load(Ordering::Acquire);
        let lag_only = self.lag_only.load(Ordering::Acquire);
        let episodes = self.episodes.load(Ordering::Acquire);
        let crossed = episodes != episodes_before;
        CandleSinkReading {
            suspect: suspect || crossed,
            // What was read may belong to the episode before: assume the worse.
            lag_only: lag_only && !crossed,
            episodes,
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
}
