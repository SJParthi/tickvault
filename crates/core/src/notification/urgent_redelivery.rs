//! Minutes-long re-send of High and Critical pages.
//!
//! The per-page retry ladder in `service.rs` makes three attempts about
//! 300 ms apart. A Telegram or network fault longer than that lost the page
//! for good, and nothing sent it again. A High or Critical page whose ladder
//! ran out for a reason that can pass (network, 5xx, 429) now waits here and
//! one background task re-sends it with a growing wait, for up to
//! [`URGENT_REDELIVERY_BUDGET_SECS`].
//!
//! # Rules
//!
//! - **Callers never wait.** [`UrgentRedelivery::offer`] pushes under a short
//!   lock. The task starts with the first waiting page and ends when the
//!   queue is empty, so an idle process runs nothing.
//! - **Bounded.** At most [`URGENT_REDELIVERY_CAPACITY`] pages wait. A page
//!   that does not fit, that Telegram refuses, or that is still failing after
//!   the budget is counted on `tv_telegram_dropped_total{reason="send_failed"}`
//!   and logged as TELEGRAM-01, as every lost page was before.
//! - **Nothing accepted is sent again.** A part leaves the queue the moment
//!   Telegram answers 2xx. An episode page is dropped from the queue when a
//!   newer message for the same episode lands first.
//! - **A late page says so.** It names the time of the first try, and, when
//!   its episode closed while it waited, that the problem has cleared.
//!
//! # Honest limits
//!
//! - The queue is in memory: a crash loses the waiting pages. A clean stop
//!   tries them once more, then counts what is left.
//! - A request that timed out after Telegram had accepted it cannot be told
//!   from one that never arrived, so it is sent again (duplicate over drop,
//!   the same choice the short ladder makes).
//! - While one page is failing, later ones wait up to the current backoff
//!   (at most [`URGENT_REDELIVERY_BACKOFF_CAP_SECS`], or the wait Telegram
//!   asks for) after Telegram is back.
//!
//! Cold path only: O(waiting pages) per call, at most 64.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use secrecy::SecretString;
use tracing::{error, info, warn};

use tickvault_common::error_code::ErrorCode;

use super::episode::{EpisodeKey, EpisodeRegistry, format_ist_12h};
use super::events::Severity;
use super::service::{
    EpisodeKeyLocks, SHUTDOWN_FLUSH_TIMEOUT_SECS, TelegramSendOutcome, epoch_ms_now,
    monotonic_ms_now, send_telegram_message_capture,
};

/// Most pages that can wait for a re-send at once.
pub(crate) const URGENT_REDELIVERY_CAPACITY: usize = 64;

/// Wait before the first re-send; doubled after every failed one.
pub(crate) const URGENT_REDELIVERY_BACKOFF_INITIAL_SECS: u64 = 5;

/// Longest wait between two re-sends.
pub(crate) const URGENT_REDELIVERY_BACKOFF_CAP_SECS: u64 = 120;

/// How long a page is re-sent before it is given up and counted as lost.
pub(crate) const URGENT_REDELIVERY_BUDGET_SECS: u64 = 900;

/// Longest `retry_after` honoured from a 429 answer on this path.
pub(crate) const URGENT_REDELIVERY_RETRY_AFTER_CAP_SECS: u64 = 300;

/// Pause between two pages once Telegram answers again (its per-chat rate).
pub(crate) const URGENT_REDELIVERY_SPACING_SECS: u64 = 1;

/// Longest the shutdown waits for the last try, inside the notifier's own
/// shutdown bound (`SHUTDOWN_FLUSH_TIMEOUT_SECS`).
pub(crate) const URGENT_SHUTDOWN_FLUSH_SECS: u64 = 5;

const _: () = assert!(
    URGENT_SHUTDOWN_FLUSH_SECS < SHUTDOWN_FLUSH_TIMEOUT_SECS,
    "the last try must fit inside the notifier's shutdown bound"
);

const REDELIVERY_COUNTER: &str = "tv_telegram_redelivery_total";
const OUTCOME_QUEUED: &str = "queued";
const OUTCOME_DELIVERED: &str = "delivered";
const OUTCOME_SUPERSEDED: &str = "superseded";
const OUTCOME_GAVE_UP: &str = "gave_up";
const OUTCOME_QUEUE_FULL: &str = "queue_full";

/// The pacing knobs; tests shorten them.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RedeliveryTimings {
    pub(crate) initial: Duration,
    pub(crate) cap: Duration,
    pub(crate) budget: Duration,
    pub(crate) spacing: Duration,
}

impl Default for RedeliveryTimings {
    fn default() -> Self {
        Self {
            initial: Duration::from_secs(URGENT_REDELIVERY_BACKOFF_INITIAL_SECS),
            cap: Duration::from_secs(URGENT_REDELIVERY_BACKOFF_CAP_SECS),
            budget: Duration::from_secs(URGENT_REDELIVERY_BUDGET_SECS),
            spacing: Duration::from_secs(URGENT_REDELIVERY_SPACING_SECS),
        }
    }
}

/// What the re-send task needs to reach Telegram and the episode registry.
pub(crate) struct RedeliveryTransport {
    pub(crate) client: reqwest::Client,
    pub(crate) base_url: String,
    pub(crate) bot_token: SecretString,
    pub(crate) chat_id: String,
    pub(crate) episodes: Arc<EpisodeRegistry>,
    /// The service's episode lock: held while an episode page is sent, so it
    /// can never race a live send or edit of the same episode.
    pub(crate) episode_lock: Arc<tokio::sync::Mutex<()>>,
}

/// The episode a waiting page belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct EpisodeLink {
    pub(crate) key: EpisodeKey,
    /// `true` when the episode already had a Telegram message and this page
    /// replaces it; `false` when nothing about the episode was delivered.
    pub(crate) had_bubble: bool,
}

/// One page to re-send: the parts Telegram has not accepted, in order.
#[derive(Debug, Clone)]
pub(crate) struct UrgentPage {
    pub(crate) severity: Severity,
    pub(crate) topic: &'static str,
    pub(crate) parts: VecDeque<String>,
    pub(crate) episode: Option<EpisodeLink>,
}

impl UrgentPage {
    /// A page of one message.
    pub(crate) fn single(
        severity: Severity,
        topic: &'static str,
        text: &str,
        episode: Option<EpisodeLink>,
    ) -> Self {
        Self {
            severity,
            topic,
            parts: VecDeque::from([text.to_string()]),
            episode,
        }
    }
}

#[derive(Debug)]
struct WaitingPage {
    id: u64,
    page: UrgentPage,
    /// Wall clock of the first failed try, for the "Sent late" line only.
    first_failed_ms: u64,
    deadline: Instant,
}

#[derive(Debug, Default)]
struct QueueState {
    pages: VecDeque<WaitingPage>,
    next_id: u64,
    task_running: bool,
    /// Set at shutdown: no page is taken after it.
    closed: bool,
}

/// The part one attempt sends.
struct HeadPart {
    text: String,
    first_failed_ms: u64,
    episode: Option<EpisodeLink>,
}

/// Result of one attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Attempt {
    /// Nothing is waiting.
    Empty,
    /// A part was delivered or a page left the queue; go on.
    Progress,
    /// Telegram could not be reached; wait, at least as long as it asked.
    Retry { retry_after_secs: Option<u64> },
}

/// The bounded queue of undelivered High/Critical pages.
pub(crate) struct UrgentRedelivery {
    /// `None` in no-op mode: every offer is refused.
    transport: Option<RedeliveryTransport>,
    /// Sharded per-`EpisodeKey` async locks shared with `NotificationService`
    /// so redelivering one episode never blocks unrelated episodes or shutdown
    /// alerts. When `None` (standalone unit fixtures), falls back to
    /// `transport.episode_lock`.
    episode_locks: Option<Arc<EpisodeKeyLocks>>,
    timings: RedeliveryTimings,
    state: Mutex<QueueState>,
    /// One attempt at a time: the task and the shutdown flush never send the
    /// same part twice. Lock order: this, then the episode lock, then `state`.
    attempt_lock: tokio::sync::Mutex<()>,
    /// Wakes the background sleep immediately on shutdown so the task exits
    /// instead of sleeping out a backoff interval.
    wake_shutdown: tokio::sync::Notify,
}

impl UrgentRedelivery {
    pub(crate) fn new(transport: Option<RedeliveryTransport>) -> Self {
        if transport.is_some() {
            for outcome in [
                OUTCOME_QUEUED,
                OUTCOME_DELIVERED,
                OUTCOME_SUPERSEDED,
                OUTCOME_GAVE_UP,
                OUTCOME_QUEUE_FULL,
            ] {
                metrics::counter!(REDELIVERY_COUNTER, "outcome" => outcome).increment(0);
            }
        }
        Self {
            transport,
            episode_locks: None,
            timings: RedeliveryTimings::default(),
            state: Mutex::new(QueueState::default()),
            attempt_lock: tokio::sync::Mutex::new(()),
            wake_shutdown: tokio::sync::Notify::new(),
        }
    }

    /// Attaches the service's sharded per-`EpisodeKey` async locks so episode
    /// redeliveries serialize strictly on their own `EpisodeKey` shard.
    #[must_use]
    pub(super) fn with_episode_locks(mut self, episode_locks: Arc<EpisodeKeyLocks>) -> Self {
        self.episode_locks = Some(episode_locks);
        self
    }

    fn lock_state(&self) -> MutexGuard<'_, QueueState> {
        match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    /// Keeps a page whose short ladder ended in `outcome`. `true` when the
    /// page is now waiting for a re-send; `false` when it is lost and the
    /// caller must count it (below High, refused by Telegram, queue full, or
    /// no transport).
    pub(crate) fn keep_failed(
        self: &Arc<Self>,
        outcome: TelegramSendOutcome,
        page: UrgentPage,
    ) -> bool {
        matches!(outcome, TelegramSendOutcome::Transient { .. })
            && page.severity >= Severity::High
            && self.offer(page)
    }

    /// Queues a page and starts the re-send task when it is not running.
    /// Must be called inside a tokio runtime. An older page of the same
    /// episode is replaced, keeping the time of its first try.
    pub(crate) fn offer(self: &Arc<Self>, page: UrgentPage) -> bool {
        if self.transport.is_none() || page.parts.is_empty() {
            return false;
        }
        let (severity, topic) = (page.severity, page.topic);
        let mut state = self.lock_state();
        if state.closed {
            return false;
        }
        let mut first_failed_ms = epoch_ms_now();
        if let Some(key) = page.episode.map(|link| link.key)
            && let Some(at) = state
                .pages
                .iter()
                .position(|waiting| waiting.page.episode.is_some_and(|link| link.key == key))
            && let Some(older) = state.pages.remove(at)
        {
            first_failed_ms = older.first_failed_ms;
        }
        if state.pages.len() >= URGENT_REDELIVERY_CAPACITY {
            drop(state);
            metrics::counter!(REDELIVERY_COUNTER, "outcome" => OUTCOME_QUEUE_FULL).increment(1);
            return false;
        }
        let id = state.next_id;
        state.next_id = id.wrapping_add(1);
        state.pages.push_back(WaitingPage {
            id,
            page,
            first_failed_ms,
            deadline: Instant::now() + self.timings.budget,
        });
        let waiting = state.pages.len();
        let start_task = !state.task_running;
        state.task_running = true;
        drop(state);
        metrics::counter!(REDELIVERY_COUNTER, "outcome" => OUTCOME_QUEUED).increment(1);
        warn!(
            target: "notification",
            code = ErrorCode::Telegram01Dropped.code_str(),
            source = "urgent_redelivery_queued",
            topic,
            severity = severity.as_label(),
            waiting,
            "TELEGRAM-01: a High/Critical page is not delivered yet; it is re-sent in the background"
        );
        if start_task {
            tokio::spawn(Arc::clone(self).run());
        }
        true
    }

    /// Drops the waiting page of an episode a newer message just covered.
    /// Call with the episode lock held.
    pub(crate) fn forget_episode(&self, key: EpisodeKey) {
        let removed = {
            let mut state = self.lock_state();
            let before = state.pages.len();
            state
                .pages
                .retain(|waiting| waiting.page.episode.is_none_or(|link| link.key != key));
            before.saturating_sub(state.pages.len())
        };
        if removed > 0 {
            metrics::counter!(REDELIVERY_COUNTER, "outcome" => OUTCOME_SUPERSEDED)
                .increment(removed as u64);
        }
    }

    /// The re-send task: ends when nothing is waiting.
    async fn run(self: Arc<Self>) {
        let mut backoff = self.timings.initial;
        let mut wait = backoff;
        loop {
            let notified = self.wake_shutdown.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.lock_state().closed {
                let _stopped = self.stop_if_idle();
                return;
            }
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                _ = notified => {
                    if self.lock_state().closed {
                        let _stopped = self.stop_if_idle();
                        return;
                    }
                }
            }
            match self.attempt_head().await {
                Attempt::Empty => {
                    if self.stop_if_idle() {
                        return;
                    }
                    backoff = self.timings.initial;
                    wait = backoff;
                }
                Attempt::Progress => {
                    backoff = self.timings.initial;
                    wait = self.timings.spacing;
                }
                Attempt::Retry { retry_after_secs } => {
                    backoff = backoff.saturating_mul(2).min(self.timings.cap);
                    wait = backoff.max(Duration::from_secs(
                        retry_after_secs
                            .unwrap_or(0)
                            .min(URGENT_REDELIVERY_RETRY_AFTER_CAP_SECS),
                    ));
                }
            }
        }
    }

    /// Marks the task stopped, under the same lock `offer` starts it under,
    /// so a page pushed at that moment always has a task.
    fn stop_if_idle(&self) -> bool {
        let mut state = self.lock_state();
        if state.pages.is_empty() {
            state.task_running = false;
        }
        !state.task_running
    }

    /// Sends the first unsent part of the first waiting page once.
    async fn attempt_head(&self) -> Attempt {
        let Some(transport) = self.transport.as_ref() else {
            return Attempt::Empty;
        };
        let _one_attempt = self.attempt_lock.lock().await;
        let head = self
            .lock_state()
            .pages
            .front()
            .map(|waiting| (waiting.id, waiting.page.episode.map(|link| link.key)));
        let Some((id, episode_key)) = head else {
            return Attempt::Empty;
        };
        let _episode_guard = match episode_key {
            Some(key) => {
                if let Some(locks) = self.episode_locks.as_ref() {
                    Some(locks.lock_for(key).lock().await)
                } else {
                    Some(transport.episode_lock.lock().await)
                }
            }
            None => None,
        };
        // Read again: a live message may have replaced the page while this
        // attempt waited for the episode lock.
        let Some(part) = self.head_part(id) else {
            return Attempt::Progress;
        };
        let mut cleared = false;
        if let Some(link) = part.episode
            && !transport
                .episodes
                .snapshot()
                .iter()
                .any(|live| live.key == link.key)
        {
            if link.had_bubble {
                // The close line already told the operator how it ended.
                self.forget_episode(link.key);
                return Attempt::Progress;
            }
            cleared = true;
        }
        let text = render_late(&part.text, part.first_failed_ms, cleared);
        let (outcome, message_id) = send_telegram_message_capture(
            &transport.client,
            &transport.base_url,
            &transport.bot_token,
            &transport.chat_id,
            &text,
        )
        .await;
        match outcome {
            TelegramSendOutcome::Success => {
                if let Some(link) = part.episode {
                    let (now_ms, mono_ms) = (epoch_ms_now(), monotonic_ms_now());
                    if link.had_bubble {
                        transport
                            .episodes
                            .replace_message_id_with_mono(link.key, message_id, now_ms, mono_ms);
                    } else {
                        transport
                            .episodes
                            .record_sent_with_mono(link.key, message_id, now_ms, mono_ms);
                    }
                }
                self.part_accepted(id);
                Attempt::Progress
            }
            TelegramSendOutcome::Permanent => {
                let refused = {
                    let mut state = self.lock_state();
                    let at = state.pages.iter().position(|waiting| waiting.id == id);
                    at.and_then(|at| state.pages.remove(at))
                };
                if let Some(page) = refused {
                    give_up(&page, "refused");
                }
                Attempt::Progress
            }
            TelegramSendOutcome::Transient { retry_after_secs } => {
                self.after_transient_failure(Instant::now());
                Attempt::Retry { retry_after_secs }
            }
        }
    }

    fn head_part(&self, id: u64) -> Option<HeadPart> {
        let state = self.lock_state();
        let waiting = state.pages.iter().find(|waiting| waiting.id == id)?;
        Some(HeadPart {
            text: waiting.page.parts.front()?.clone(),
            first_failed_ms: waiting.first_failed_ms,
            episode: waiting.page.episode,
        })
    }

    /// Telegram accepted the first part of page `id`: it is never sent again.
    fn part_accepted(&self, id: u64) {
        let delivered = {
            let mut state = self.lock_state();
            let Some(at) = state.pages.iter().position(|waiting| waiting.id == id) else {
                return;
            };
            let parts_left = state.pages.get_mut(at).map_or(0, |waiting| {
                let _accepted = waiting.page.parts.pop_front();
                waiting.page.parts.len()
            });
            if parts_left > 0 {
                return;
            }
            state.pages.remove(at)
        };
        if let Some(waiting) = delivered {
            metrics::counter!(REDELIVERY_COUNTER, "outcome" => OUTCOME_DELIVERED).increment(1);
            info!(
                target: "notification",
                topic = waiting.page.topic,
                severity = waiting.page.severity.as_label(),
                "notification: a delayed High/Critical page was delivered"
            );
        }
    }

    /// Moves the failed page to the back, so one page Telegram keeps failing
    /// on cannot hold back the others, and gives up every page whose budget
    /// is spent.
    fn after_transient_failure(&self, now: Instant) {
        let expired: Vec<WaitingPage> = {
            let mut state = self.lock_state();
            if state.pages.len() > 1 {
                state.pages.rotate_left(1);
            }
            let mut expired = Vec::new();
            let mut kept = VecDeque::with_capacity(state.pages.len());
            for waiting in state.pages.drain(..) {
                if now >= waiting.deadline {
                    expired.push(waiting);
                } else {
                    kept.push_back(waiting);
                }
            }
            state.pages = kept;
            expired
        };
        for page in &expired {
            give_up(page, "budget_spent");
        }
    }

    /// Shutdown: tries the waiting pages once more within
    /// [`URGENT_SHUTDOWN_FLUSH_SECS`], stopping at the first failure, then
    /// counts and logs each page still waiting. Pages offered later are
    /// refused, so their sender counts them.
    pub(crate) async fn flush_at_shutdown(&self) {
        let last_try = async { while self.attempt_head().await == Attempt::Progress {} };
        let timed_out =
            tokio::time::timeout(Duration::from_secs(URGENT_SHUTDOWN_FLUSH_SECS), last_try)
                .await
                .is_err();
        let left: VecDeque<WaitingPage> = {
            let mut state = self.lock_state();
            state.closed = true;
            std::mem::take(&mut state.pages)
        };
        self.wake_shutdown.notify_waiters();
        let reason = if timed_out {
            "shutdown_timeout"
        } else {
            "shutdown"
        };
        for page in &left {
            give_up(page, reason);
        }
    }

    /// The same queue with other pacing (production paces in minutes).
    #[cfg(test)]
    pub(crate) fn retimed(self, timings: RedeliveryTimings) -> Self {
        Self { timings, ..self }
    }

    /// Pages waiting now.
    #[cfg(test)]
    pub(crate) fn waiting(&self) -> usize {
        self.lock_state().pages.len()
    }
}

/// Counts and logs one lost page.
fn give_up(waiting: &WaitingPage, reason: &'static str) {
    metrics::counter!(REDELIVERY_COUNTER, "outcome" => OUTCOME_GAVE_UP).increment(1);
    metrics::counter!("tv_telegram_dropped_total", "reason" => "send_failed").increment(1);
    error!(
        target: "notification",
        code = ErrorCode::Telegram01Dropped.code_str(),
        source = "urgent_redelivery_gave_up",
        reason,
        topic = waiting.page.topic,
        severity = waiting.page.severity.as_label(),
        parts_left = waiting.page.parts.len(),
        "TELEGRAM-01: a High/Critical page was not delivered after the background re-sends — the operator did NOT get it on Telegram"
    );
}

/// Adds the "Sent late" line, so an old page never reads as a new problem.
fn render_late(body: &str, first_failed_ms: u64, cleared: bool) -> String {
    let first_try = format_ist_12h(first_failed_ms);
    let ended = if cleared {
        " This problem has since cleared."
    } else {
        ""
    };
    format!("{body}\n\nSent late: first tried at {first_try} IST.{ended}")
}

#[cfg(test)]
#[path = "urgent_redelivery_tests.rs"]
mod tests;

#[cfg(test)]
mod wave45_locks_tests {
    use super::*;

    #[test]
    fn test_with_episode_locks_wave45() {
        let locks = Arc::new(EpisodeKeyLocks::new());
        let redelivery = UrgentRedelivery::new(None).with_episode_locks(Arc::clone(&locks));
        assert!(
            redelivery
                .episode_locks
                .as_ref()
                .is_some_and(|attached| Arc::ptr_eq(attached, &locks))
        );
    }
}
