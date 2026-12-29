//! The owner's trading buttons: stop all, pause one strategy, close
//! everything, resume (practice trading only).
//!
//! One process-wide [`OWNER`] holds the owner's decisions. The API sets them,
//! the live paper chain and the order runtime read them, and a small file
//! ([`OWNER_CONTROL_PATH`]) keeps them across restarts and across the 16:00
//! daily reset: a stop stays a stop until the owner resumes.
//!
//! # The entry gate
//!
//! Each gate is one `AtomicI64`, the earliest decision time (IST epoch
//! nanoseconds) that may still open a trade: `i64::MAX` while stopped or
//! paused, the resume instant after a resume, `0` when never used. So one
//! load and one compare answer both "is it stopped" and "was this signal
//! decided before the owner pressed resume" (an old signal never fires on
//! resume). [`OwnerControl::entry_block`] reads two of them: O(1), no lock,
//! no allocation. It is asked per order decision, never per tick, and only
//! for entries: an exit is never asked.
//!
//! # Fails closed
//!
//! * A file that is present but cannot be read or checked starts STOPPED.
//! * A stop takes effect in memory first; if it cannot be saved the answer
//!   says so and the save is tried again.
//! * A resume is saved first; if that fails the stop stays.
//! * A resume names the press it answers (`seq`): one that arrives late, for
//!   an older stop, never releases a newer one.
//! * A resume is refused while the order runtime is silent, halted for
//!   another reason, or still over the daily loss limit.
//!
//! Off by default (`[trading_control] enabled = false`): every gate reads
//! `0`, nothing is blocked and every command is refused.

use std::collections::HashSet;
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError, TryLockError};

use serde::{Deserialize, Serialize};

/// The state file, beside the app's other small state files.
pub const OWNER_CONTROL_PATH: &str = "data/state/owner-control.json";
/// Strategies (by recipe name) one process can tell apart.
pub const MAX_STRATEGY_SLOTS: usize = 32;
/// Maximum distinct paused strategy records kept in [`ControlDoc::paused`].
pub(crate) const MAX_PAUSED_RECORDS: usize = 64;
/// Longest strategy name accepted.
pub const MAX_RECIPE_NAME_BYTES: usize = 64;
/// Longest request id accepted.
pub const MAX_REQUEST_ID_BYTES: usize = 64;
/// How old the order runtime's last report may be before it counts as
/// silent. It reports once a second.
pub const RUNTIME_SILENT_SECS: i64 = 5;
/// Request ids remembered, so a repeated press is harmless.
const RECENT_REQUESTS: usize = 64;
/// Largest state file read.
const MAX_FILE_BYTES: u64 = 64 * 1024;
const DOC_VERSION: u32 = 1;
const NANOS_PER_SEC: i64 = 1_000_000_000;
/// A gate value no decision time can reach.
const BLOCKED: i64 = i64::MAX;
/// Monotonic per-process counter for unique atomic temp filenames.
static WRITE_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[cfg(all(
    target_os = "linux",
    any(
        target_arch = "aarch64",
        target_arch = "arm",
        target_arch = "powerpc",
        target_arch = "powerpc64"
    )
))]
const UNIX_O_NOFOLLOW: i32 = 0x8000;
#[cfg(all(
    target_os = "linux",
    not(any(
        target_arch = "aarch64",
        target_arch = "arm",
        target_arch = "powerpc",
        target_arch = "powerpc64"
    ))
))]
const UNIX_O_NOFOLLOW: i32 = 0x20000;
#[cfg(any(
    target_os = "macos",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
const UNIX_O_NOFOLLOW: i32 = 0x100;
#[cfg(all(
    unix,
    not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))
))]
const UNIX_O_NOFOLLOW: i32 = 0;

#[cfg(target_os = "linux")]
const UNIX_O_NONBLOCK: i32 = 0x800;
#[cfg(any(
    target_os = "macos",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
const UNIX_O_NONBLOCK: i32 = 0x4;
#[cfg(all(
    unix,
    not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))
))]
const UNIX_O_NONBLOCK: i32 = 0;

/// Why an entry is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryBlock {
    /// The owner stopped all new trades (or this signal is older than the
    /// owner's resume).
    StoppedAll,
    /// The owner paused this strategy (or the signal is older than its
    /// resume, or the strategy has no slot).
    Paused,
}

/// One press.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// No new trades.
    Stop,
    /// Stop, then close every open paper position.
    CloseAll,
    /// Allow new trades again; `seq` is the state the owner was looking at.
    Resume { seq: u64 },
    /// No new trades from one strategy.
    Pause { recipe: String },
    /// Allow one strategy again.
    Unpause { recipe: String, seq: u64 },
}

impl Action {
    /// The action's name on the wire and in the audit row.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Stop => "stop",
            Self::CloseAll => "close-all",
            Self::Resume { .. } => "resume",
            Self::Pause { .. } => "pause",
            Self::Unpause { .. } => "unpause",
        }
    }

    /// The strategy named, or `all`.
    #[must_use]
    pub fn scope(&self) -> &str {
        match self {
            Self::Pause { recipe } | Self::Unpause { recipe, .. } => recipe,
            _ => "all",
        }
    }
}

/// Why a press was refused. Nothing changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// `[trading_control] enabled = false`.
    SwitchedOff,
    /// The app has not read the state file yet.
    NotReady,
    BadRequestId,
    BadStrategyName,
    /// The state changed since the owner's page was loaded.
    StaleView,
    /// Nothing to resume.
    NotStopped,
    /// No room for another strategy name.
    TooManyStrategies,
    /// The order runtime has not reported in the last seconds.
    RuntimeSilent,
    /// Trading is also halted for a reason the owner's resume may not clear.
    HaltedForOtherReason,
    /// The day's loss is still over the limit.
    LossLimitBroken,
    /// The resume could not be saved, so the stop stays.
    NotSaved,
}

impl Refusal {
    /// The plain words shown to the owner.
    #[must_use]
    pub const fn plain(self) -> &'static str {
        match self {
            Self::SwitchedOff => "The trading buttons are switched off in the app's settings.",
            Self::NotReady => "The app is still starting. Try again in a minute.",
            Self::BadRequestId => "The request had no valid id. Reload the page and try again.",
            Self::BadStrategyName => "That is not a valid strategy name.",
            Self::StaleView => {
                "The state changed since this page was loaded. Press Check, then try again."
            }
            Self::NotStopped => "Nothing to resume: it is not stopped.",
            Self::TooManyStrategies => "Too many strategy names are in use.",
            Self::RuntimeSilent => {
                "Not resumed: the order engine is not answering, so its state is unknown."
            }
            Self::HaltedForOtherReason => {
                "Not resumed: trading is also halted for a safety reason that this button cannot clear."
            }
            Self::LossLimitBroken => "Not resumed: today's loss is still over the daily limit.",
            Self::NotSaved => "Not resumed: the change could not be saved, so the stop stays.",
        }
    }
}

/// How a close-everything ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CloseOutcome {
    /// The paper book was read as flat.
    Flat,
    /// The daily reset cleared the paper book before every position was
    /// closed. Not a close.
    ClearedByDailyReset,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StopRecord {
    pub since_ist_ns: i64,
    /// `owner`, or `state_file_unreadable`.
    pub cause: String,
    /// The press whose halt message has not gone out yet; `None` once it has,
    /// so a stop kept overnight is applied again without a message. In the
    /// file only until then: a file without it reads as already told, and an
    /// older program can read it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub untold_seq: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CloseRecord {
    pub requested_ist_ns: i64,
    /// Open positions when pressed; `None` when the runtime was silent.
    pub open_at_request: Option<u32>,
    pub outcome: Option<CloseOutcome>,
    pub finished_ist_ns: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PauseRecord {
    pub recipe: String,
    pub since_ist_ns: i64,
}

/// What the state file holds.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControlDoc {
    pub version: u32,
    /// Moves on every press that changed something.
    pub seq: u64,
    pub stop: Option<StopRecord>,
    pub close: Option<CloseRecord>,
    pub paused: Vec<PauseRecord>,
    /// The newest request ids, oldest first.
    pub recent: Vec<String>,
}

/// What a press did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Applied {
    /// This request id was already answered; nothing changed.
    pub repeated: bool,
    pub seq: u64,
    /// The new state is on disk.
    pub saved: bool,
    /// A resume ended a close-everything that had not finished.
    pub close_dropped: bool,
}

/// Why trading is halted in the risk engine, as the runtime reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeHalt {
    None,
    /// Only the owner's own stop.
    Owner,
    /// A loss limit, a safety-file fault, a capacity limit or an order-side
    /// halt.
    Other,
}

/// The order runtime's once-a-second report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuntimeReport {
    pub at_ist_ns: i64,
    /// The newest press the runtime has acted on.
    pub seq: u64,
    pub halt: RuntimeHalt,
    pub loss_limit_broken: bool,
    pub open_positions: u32,
}

/// What the state file read said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadedDoc {
    Absent,
    Doc(Box<ControlDoc>),
    Unreadable(String),
}

/// A copy of the owner's state for the status answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub enabled: bool,
    pub ready: bool,
    /// Every change so far is on disk.
    pub saved: bool,
    pub doc: ControlDoc,
}

#[derive(Debug)]
struct Inner {
    doc: ControlDoc,
    path: Option<PathBuf>,
    unsaved: bool,
    /// Gate values while not blocked: the last resume instants.
    all_open_from: i64,
    slot_open_from: [i64; MAX_STRATEGY_SLOTS],
}

/// The owner's decisions. See the module doc.
#[derive(Debug)]
pub struct OwnerControl {
    enabled: AtomicBool,
    ready: AtomicBool,
    all_gate: AtomicI64,
    slot_gates: [AtomicI64; MAX_STRATEGY_SLOTS],
    slot_names: [OnceLock<String>; MAX_STRATEGY_SLOTS],
    /// Slots whose strategy a chain in this process runs.
    slot_running: [AtomicBool; MAX_STRATEGY_SLOTS],
    /// Whether a close-everything is currently unfinished (separate from
    /// `close_from` so even `i64::MIN` is representable without deadlock).
    close_active: AtomicBool,
    /// The instant of an unfinished close-everything (valid while `close_active`).
    close_from: AtomicI64,
    seq: AtomicU64,
    /// A stop is in force and its halt message has gone out.
    stop_told: AtomicBool,
    unsaved: AtomicBool,
    /// Latest runtime report; locked briefly (never across disk I/O) so reads
    /// are strictly tear-free. Lock order: `inner -> rt`.
    rt: Mutex<Option<RuntimeReport>>,
    /// Mirror of `inner.doc.recent`, updated on every `publish` (never held
    /// across disk I/O), so duplicate `Stop`/`CloseAll` request ids do not
    /// transiently slam `all_gate = BLOCKED` before acquiring `inner`.
    /// Lock order: `inner -> recent_ids`.
    recent_ids: Mutex<Vec<String>>,
    inner: Mutex<Inner>,
}

/// The process-wide state every production reader uses.
pub static OWNER: OwnerControl = OwnerControl::new();

impl Default for OwnerControl {
    fn default() -> Self {
        Self::new()
    }
}

impl OwnerControl {
    /// Switched off, nothing blocked.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            enabled: AtomicBool::new(false),
            ready: AtomicBool::new(false),
            all_gate: AtomicI64::new(0),
            slot_gates: [const { AtomicI64::new(0) }; MAX_STRATEGY_SLOTS],
            slot_names: [const { OnceLock::new() }; MAX_STRATEGY_SLOTS],
            slot_running: [const { AtomicBool::new(false) }; MAX_STRATEGY_SLOTS],
            close_active: AtomicBool::new(false),
            close_from: AtomicI64::new(0),
            seq: AtomicU64::new(0),
            stop_told: AtomicBool::new(false),
            unsaved: AtomicBool::new(false),
            rt: Mutex::new(None),
            recent_ids: Mutex::new(Vec::new()),
            inner: Mutex::new(Inner {
                doc: ControlDoc {
                    version: DOC_VERSION,
                    seq: 0,
                    stop: None,
                    close: None,
                    paused: Vec::new(),
                    recent: Vec::new(),
                },
                path: None,
                unsaved: false,
                all_open_from: 0,
                slot_open_from: [0; MAX_STRATEGY_SLOTS],
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Reads the state file and switches the buttons on. A file that cannot
    /// be read or checked starts stopped. Cold, once at boot, before the
    /// first order. Returns what the file said.
    pub fn load(&self, path: &Path, now_ist_ns: i64) -> LoadedDoc {
        let loaded = read_doc(path);
        let mut inner = self.lock();
        inner.path = Some(path.to_path_buf());
        match &loaded {
            LoadedDoc::Absent => {}
            LoadedDoc::Doc(doc) => {
                let mut clean = (**doc).clone();
                dedup_paused(&mut clean.paused);
                inner.doc = clean;
            }
            LoadedDoc::Unreadable(_) => {
                // Above any sequence an open page can be holding, and never 0
                // (even when `now_ist_ns` is in `0..NANOS_PER_SEC`).
                let seq = u64::try_from(now_ist_ns.div_euclid(NANOS_PER_SEC))
                    .unwrap_or(1)
                    .max(1);
                inner.doc = ControlDoc {
                    version: DOC_VERSION,
                    seq,
                    stop: Some(StopRecord {
                        since_ist_ns: now_ist_ns,
                        cause: "state_file_unreadable".to_owned(),
                        untold_seq: Some(seq),
                    }),
                    ..ControlDoc::default()
                };
            }
        }
        // More paused names on disk than `MAX_PAUSED_RECORDS` (or more slots
        // occupied than `MAX_STRATEGY_SLOTS`): fail closed by stopping all
        // without burning `OnceLock` slots for non-running recipes.
        if (self.occupied_slots() > MAX_STRATEGY_SLOTS
            || inner.doc.paused.len() > MAX_PAUSED_RECORDS)
            && inner.doc.stop.is_none()
        {
            inner.doc.stop = Some(StopRecord {
                since_ist_ns: now_ist_ns,
                cause: "too_many_paused_strategies".to_owned(),
                untold_seq: Some(inner.doc.seq),
            });
        }
        self.publish(&inner);
        self.enabled.store(true, Ordering::Release);
        self.ready.store(true, Ordering::Release);
        loaded
    }

    /// Whether the buttons are switched on.
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    /// Read-only slot lookup that NEVER claims a `OnceLock` slot. O(slots).
    fn find_slot(&self, recipe: &str) -> Option<usize> {
        self.slot_names
            .iter()
            .position(|name| name.get().is_some_and(|n| n == recipe))
    }

    /// Number of currently occupied strategy slots. O(slots).
    fn occupied_slots(&self) -> usize {
        self.slot_names.iter().filter(|n| n.get().is_some()).count()
    }

    /// The slot of strategy `recipe`, taking a free one on first use. `None`
    /// when all [`MAX_STRATEGY_SLOTS`] are taken by other names. O(slots),
    /// cold: once per chain start and per paper order in the runtime.
    pub fn strategy_slot(&self, recipe: &str) -> Option<usize> {
        if let Some(i) = self.find_slot(recipe) {
            return Some(i);
        }
        // Bind the slot under `inner` so any pause already recorded in
        // `doc.paused` (e.g., before this strategy started) is copied into
        // `slot_gates[i]` before the slot index is returned.
        let inner = self.lock();
        for (i, name) in self.slot_names.iter().enumerate() {
            if name.get_or_init(|| recipe.to_owned()) == recipe {
                let paused = inner.doc.paused.iter().any(|p| p.recipe == recipe);
                let value = if paused {
                    BLOCKED
                } else {
                    inner.slot_open_from[i]
                };
                self.slot_gates[i].store(value, Ordering::Release);
                return Some(i);
            }
        }
        None
    }

    /// [`Self::strategy_slot`] for a strategy that starts running here. Cold,
    /// once per chain start.
    pub fn register_strategy(&self, recipe: &str) -> Option<usize> {
        let slot = self.strategy_slot(recipe);
        if let Some(running) = slot.and_then(|s| self.slot_running.get(s)) {
            running.store(true, Ordering::Release);
        }
        slot
    }

    /// Whether a strategy of this name runs in this process, so a mistyped
    /// name is told to the owner. O(slots), cold; takes no slot.
    #[must_use]
    pub fn is_running(&self, recipe: &str) -> bool {
        self.slot_names
            .iter()
            .zip(&self.slot_running)
            .any(|(n, r)| n.get().is_some_and(|n| n == recipe) && r.load(Ordering::Acquire))
    }

    /// Why an ENTRY of the strategy in `slot`, decided at `decided_ist_ns`,
    /// may not go out; `None` lets it go. `slot` is `None` when the strategy
    /// has no slot, which is refused while the buttons are on. Never ask it
    /// for an exit. O(1), no lock, no allocation.
    #[inline]
    #[must_use]
    pub fn entry_block(&self, slot: Option<usize>, decided_ist_ns: i64) -> Option<EntryBlock> {
        if !self.is_enabled() {
            return None;
        }
        let all_gate = self.all_gate.load(Ordering::Acquire);
        if all_gate == BLOCKED || decided_ist_ns < all_gate {
            return Some(EntryBlock::StoppedAll);
        }
        match slot.and_then(|s| self.slot_gates.get(s)) {
            Some(gate) => {
                let slot_gate = gate.load(Ordering::Acquire);
                (slot_gate == BLOCKED || decided_ist_ns < slot_gate).then_some(EntryBlock::Paused)
            }
            None => Some(EntryBlock::Paused),
        }
    }

    /// Whether all new trades are stopped. One load.
    #[must_use]
    pub fn is_stopped(&self) -> bool {
        self.all_gate.load(Ordering::Acquire) == BLOCKED
    }

    /// The newest press. One load.
    #[must_use]
    pub fn seq(&self) -> u64 {
        self.seq.load(Ordering::Acquire)
    }

    /// Whether the halt message of the stop in force has already gone out.
    /// `false` while a press is still being recorded. One load. Read it AFTER
    /// [`Self::seq`]: a new press is then never taken for an old one.
    #[must_use]
    pub fn stop_told(&self) -> bool {
        self.stop_told.load(Ordering::Acquire)
    }

    /// The runtime's word that the halt message went out for the stop as of
    /// press `seq`. Saved by the next [`Self::retry_save`]. `false` when it
    /// could not be noted now; ask again next second. Never waits, like
    /// [`Self::finish_close`]. A press newer than `seq` stays untold.
    pub fn note_stop_told(&self, seq: u64) -> bool {
        let mut inner = match self.inner.try_lock() {
            Ok(inner) => inner,
            Err(TryLockError::Poisoned(held)) => held.into_inner(),
            Err(TryLockError::WouldBlock) => return false,
        };
        // A state no press ever wrote stands for a file that could not be
        // read: that file is left as it is, not written over by a note.
        let pressed = !inner.doc.recent.is_empty();
        if let Some(stop) = inner.doc.stop.as_mut()
            && stop.untold_seq.is_some_and(|untold| untold <= seq)
        {
            stop.untold_seq = None;
            inner.unsaved |= pressed;
            self.publish(&inner);
        }
        true
    }

    /// When an unfinished close-everything was pressed. Lock-free, O(1).
    #[inline]
    #[must_use]
    pub fn close_pending(&self) -> Option<i64> {
        if !self.close_active.load(Ordering::Acquire) {
            return None;
        }
        Some(self.close_from.load(Ordering::Acquire))
    }

    /// Whether a change still has to reach the disk. One load.
    #[must_use]
    pub fn needs_save(&self) -> bool {
        self.unsaved.load(Ordering::Acquire)
    }

    /// Writes the state file again after a failed write. Blocking; call off
    /// the runtime workers. `true` when the state is on disk.
    pub fn retry_save(&self) -> bool {
        let mut inner = self.lock();
        if inner.unsaved {
            save_inner(&mut inner);
            self.unsaved.store(inner.unsaved, Ordering::Release);
        }
        !inner.unsaved
    }

    /// Records the order runtime's report atomically (tear-free). Once a second.
    pub fn note_runtime(&self, r: RuntimeReport) {
        let mut slot = self.rt.lock().unwrap_or_else(PoisonError::into_inner);
        *slot = Some(r);
    }

    /// The runtime's last report, or `None` when it is older than
    /// [`RUNTIME_SILENT_SECS`] (or stamped ahead of the clock by more).
    #[must_use]
    pub fn runtime(&self, now_ist_ns: i64) -> Option<RuntimeReport> {
        let report = (*self.rt.lock().unwrap_or_else(PoisonError::into_inner))?;
        let limit = RUNTIME_SILENT_SECS.saturating_mul(NANOS_PER_SEC);
        if report.at_ist_ns == 0
            || now_ist_ns.saturating_sub(report.at_ist_ns).saturating_abs() > limit
        {
            return None;
        }
        Some(report)
    }

    /// The runtime's word on an unfinished close-everything pressed at
    /// `requested_ist_ns`. Saved by the next [`Self::retry_save`]. `true`
    /// when it ended that close. Never waits: a press or a save stuck on a
    /// slow disk holds the lock, and the order runtime asks again next second.
    pub fn finish_close(
        &self,
        requested_ist_ns: i64,
        outcome: CloseOutcome,
        now_ist_ns: i64,
    ) -> bool {
        let mut inner = match self.inner.try_lock() {
            Ok(inner) => inner,
            Err(TryLockError::Poisoned(held)) => held.into_inner(),
            Err(TryLockError::WouldBlock) => return false,
        };
        let ended = match inner.doc.close.as_mut() {
            Some(c) if c.outcome.is_none() && c.requested_ist_ns == requested_ist_ns => {
                c.outcome = Some(outcome);
                c.finished_ist_ns = Some(now_ist_ns);
                true
            }
            _ => false,
        };
        if ended {
            inner.unsaved = true;
            self.publish(&inner);
        }
        ended
    }

    /// The owner's state. Takes the lock a save may hold, so call it off the
    /// runtime workers.
    #[must_use]
    pub fn snapshot(&self) -> Snapshot {
        let inner = self.lock();
        Snapshot {
            enabled: self.is_enabled(),
            ready: self.ready.load(Ordering::Acquire),
            saved: !inner.unsaved,
            doc: inner.doc.clone(),
        }
    }

    /// Carries out one press. Blocking (it writes the state file); call it
    /// off the runtime workers.
    ///
    /// # Errors
    /// The reason nothing changed.
    pub fn apply(
        &self,
        action: &Action,
        request_id: &str,
        now_ist_ns: i64,
    ) -> Result<Applied, Refusal> {
        if !self.is_enabled() {
            return Err(Refusal::SwitchedOff);
        }
        if !self.ready.load(Ordering::Acquire) {
            return Err(Refusal::NotReady);
        }
        if !valid_token(request_id, MAX_REQUEST_ID_BYTES) {
            return Err(Refusal::BadRequestId);
        }
        // A new stop must not wait for a save another press is stuck in: close
        // the gate first. Skip the pre-lock slam for already-seen duplicate
        // `request_id`s so replayed requests never transiently block entries.
        let mut slammed_gate = false;
        if matches!(action, Action::Stop | Action::CloseAll) {
            let already_seen = self
                .recent_ids
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .any(|r| r == request_id);
            if !already_seen {
                self.all_gate.store(BLOCKED, Ordering::Release);
                slammed_gate = true;
            }
        }
        let mut inner = self.lock();
        if inner.doc.recent.iter().any(|r| r == request_id) {
            if slammed_gate {
                self.publish(&inner);
            }
            return Ok(Applied {
                repeated: true,
                seq: inner.doc.seq,
                saved: !inner.unsaved,
                close_dropped: false,
            });
        }
        let mut next = inner.doc.clone();
        next.version = DOC_VERSION;
        next.seq = next.seq.saturating_add(1);
        if next.recent.len() >= RECENT_REQUESTS {
            let extra = next.recent.len() + 1 - RECENT_REQUESTS;
            next.recent.drain(..extra);
        }
        next.recent.push(request_id.to_owned());
        match action {
            Action::Stop | Action::CloseAll => {
                let seq = next.seq;
                next.stop
                    .get_or_insert_with(|| StopRecord {
                        since_ist_ns: now_ist_ns,
                        cause: "owner".to_owned(),
                        untold_seq: None,
                    })
                    .untold_seq = Some(seq);
                let pending = next.close.as_ref().is_some_and(|c| c.outcome.is_none());
                if *action == Action::CloseAll && !pending {
                    next.close = Some(CloseRecord {
                        requested_ist_ns: now_ist_ns,
                        open_at_request: self.runtime(now_ist_ns).map(|r| r.open_positions),
                        outcome: None,
                        finished_ist_ns: None,
                    });
                }
                Ok(self.commit(&mut inner, next))
            }
            Action::Pause { recipe } => {
                if !valid_token(recipe, MAX_RECIPE_NAME_BYTES) {
                    return Err(Refusal::BadStrategyName);
                }
                if self.find_slot(recipe).is_none() && self.occupied_slots() >= MAX_STRATEGY_SLOTS {
                    return Err(Refusal::TooManyStrategies);
                }
                if !next.paused.iter().any(|p| p.recipe == *recipe) {
                    if next.paused.len() >= MAX_PAUSED_RECORDS {
                        return Err(Refusal::TooManyStrategies);
                    }
                    next.paused.push(PauseRecord {
                        recipe: recipe.clone(),
                        since_ist_ns: now_ist_ns,
                    });
                }
                Ok(self.commit(&mut inner, next))
            }
            Action::Resume { seq } => {
                if *seq != inner.doc.seq {
                    return Err(Refusal::StaleView);
                }
                if next.stop.is_none() {
                    return Err(Refusal::NotStopped);
                }
                self.may_resume(now_ist_ns)?;
                let close_dropped = next.close.as_ref().is_some_and(|c| c.outcome.is_none());
                next.stop = None;
                next.close = None;
                let open_from = now_ist_ns.min(BLOCKED - 1);
                self.commit_release(&mut inner, next, |i| {
                    i.all_open_from = i.all_open_from.max(open_from);
                })
                .map(|a| Applied { close_dropped, ..a })
            }
            Action::Unpause { recipe, seq } => {
                if !valid_token(recipe, MAX_RECIPE_NAME_BYTES) {
                    return Err(Refusal::BadStrategyName);
                }
                if *seq != inner.doc.seq {
                    return Err(Refusal::StaleView);
                }
                if !next.paused.iter().any(|p| p.recipe == *recipe) {
                    return Err(Refusal::NotStopped);
                }
                next.paused.retain(|p| p.recipe != *recipe);
                let slot = self.find_slot(recipe);
                let open_from = now_ist_ns.min(BLOCKED - 1);
                self.commit_release(&mut inner, next, |i| {
                    if let Some(from) = slot.and_then(|s| i.slot_open_from.get_mut(s)) {
                        *from = (*from).max(open_from);
                    }
                })
            }
        }
    }

    /// Whether the runtime's last report allows a resume.
    fn may_resume(&self, now_ist_ns: i64) -> Result<(), Refusal> {
        let r = self.runtime(now_ist_ns).ok_or(Refusal::RuntimeSilent)?;
        if r.loss_limit_broken {
            return Err(Refusal::LossLimitBroken);
        }
        if r.halt == RuntimeHalt::Other {
            return Err(Refusal::HaltedForOtherReason);
        }
        Ok(())
    }

    /// A change that only blocks more: in force first, then saved.
    fn commit(&self, inner: &mut Inner, next: ControlDoc) -> Applied {
        inner.doc = next;
        inner.unsaved = true;
        self.publish(inner);
        save_inner(inner);
        self.unsaved.store(inner.unsaved, Ordering::Release);
        Applied {
            repeated: false,
            seq: inner.doc.seq,
            saved: !inner.unsaved,
            close_dropped: false,
        }
    }

    /// A change that allows trades again: saved first, then in force. A
    /// failed save changes nothing.
    fn commit_release(
        &self,
        inner: &mut Inner,
        next: ControlDoc,
        open: impl FnOnce(&mut Inner),
    ) -> Result<Applied, Refusal> {
        let saved = inner
            .path
            .as_deref()
            .is_some_and(|p| write_doc(p, &next).is_ok());
        if !saved {
            // The rename may have happened before the folder sync failed, so
            // the state still in force is written back at once (and again by
            // `retry_save` if that fails too): a crash now must not come back
            // resumed.
            save_inner(inner);
            self.unsaved.store(inner.unsaved, Ordering::Release);
            return Err(Refusal::NotSaved);
        }
        inner.doc = next;
        inner.unsaved = false;
        open(inner);
        self.publish(inner);
        Ok(Applied {
            repeated: false,
            seq: inner.doc.seq,
            saved: true,
            close_dropped: false,
        })
    }

    /// Copies the decisions into the atomics the readers use.
    fn publish(&self, inner: &Inner) {
        let doc = &inner.doc;
        for (i, name) in self.slot_names.iter().enumerate() {
            let paused = name
                .get()
                .is_some_and(|n| doc.paused.iter().any(|p| p.recipe == *n));
            let value = if paused {
                BLOCKED
            } else {
                inner.slot_open_from[i]
            };
            self.slot_gates[i].store(value, Ordering::Release);
        }
        let all = if doc.stop.is_some() {
            BLOCKED
        } else {
            inner.all_open_from
        };
        self.all_gate.store(all, Ordering::Release);
        match doc.close.as_ref().filter(|c| c.outcome.is_none()) {
            Some(c) => {
                // Store timestamp BEFORE raising active flag so any reader
                // observing `close_active == true` sees the matching instant.
                self.close_from.store(c.requested_ist_ns, Ordering::Release);
                self.close_active.store(true, Ordering::Release);
            }
            None => {
                self.close_active.store(false, Ordering::Release);
            }
        }
        self.unsaved.store(inner.unsaved, Ordering::Release);
        let told = doc.stop.as_ref().is_some_and(|s| s.untold_seq.is_none());
        // Before the sequence: see `stop_told`.
        self.stop_told.store(told, Ordering::Release);
        self.seq.store(doc.seq, Ordering::Release);
        let mut recent = self
            .recent_ids
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        recent.clear();
        recent.extend(doc.recent.iter().cloned());
    }
}

/// Deduplicates paused records by recipe name, keeping the earliest entry.
fn dedup_paused(paused: &mut Vec<PauseRecord>) {
    let mut seen: HashSet<String> = HashSet::with_capacity(paused.len());
    paused.retain(|p| seen.insert(p.recipe.clone()));
}

fn save_inner(inner: &mut Inner) {
    inner.unsaved = inner
        .path
        .as_deref()
        .is_none_or(|p| write_doc(p, &inner.doc).is_err());
}

/// A request id or strategy name safe to log, store and put in a URL:
/// 1 to `max` characters of `A-Z a-z 0-9 . _ -`.
#[must_use]
pub fn valid_token(s: &str, max: usize) -> bool {
    !s.is_empty()
        && s.len() <= max
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// FNV-1a, 64 bits: catches a torn or edited file, not an attacker.
fn checksum(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// Reads the state file: one JSON line, then its checksum in hex.
///
/// Hardened against symlink traversal (`O_NOFOLLOW`), FIFO/special-file hangs
/// (`O_NONBLOCK` + FD `fstat` regular-file check), and TOCTOU growth (bounded
/// `.take(MAX_FILE_BYTES + 1)` read).
#[must_use]
pub fn read_doc(path: &Path) -> LoadedDoc {
    let unreadable = LoadedDoc::Unreadable;
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(UNIX_O_NOFOLLOW | UNIX_O_NONBLOCK);
    }
    let file = match opts.open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return LoadedDoc::Absent,
        Err(e) => return unreadable(e.to_string()),
    };
    let meta = match file.metadata() {
        Ok(m) => m,
        Err(e) => return unreadable(e.to_string()),
    };
    if !meta.file_type().is_file() {
        return unreadable("not a regular file".to_owned());
    }
    if meta.len() > MAX_FILE_BYTES {
        return unreadable("file too large".to_owned());
    }
    let mut raw = Vec::new();
    let cap = MAX_FILE_BYTES.saturating_add(1);
    if let Err(e) = file.take(cap).read_to_end(&mut raw) {
        return unreadable(e.to_string());
    }
    if raw.len() as u64 > MAX_FILE_BYTES {
        return unreadable("file too large".to_owned());
    }
    let text = match String::from_utf8(raw) {
        Ok(t) => t,
        Err(e) => return unreadable(e.to_string()),
    };
    let Some((json, sum)) = text.trim_end().split_once('\n') else {
        return unreadable("no checksum line".to_owned());
    };
    if sum != format!("{:016x}", checksum(json.as_bytes())) {
        return unreadable("checksum does not match".to_owned());
    }
    match serde_json::from_str::<ControlDoc>(json) {
        Ok(doc) if doc.version == DOC_VERSION => LoadedDoc::Doc(Box::new(doc)),
        Ok(doc) => unreadable(format!("unknown version {}", doc.version)),
        Err(e) => unreadable(e.to_string()),
    }
}

/// Writes the state file: a unique `0o600` temp file (`create_new`), synced,
/// renamed, folder synced.
///
/// # Errors
/// Any step failed; the old file may or may not still be there.
pub fn write_doc(path: &Path, doc: &ControlDoc) -> io::Result<()> {
    let json = serde_json::to_string(doc)?;
    let parent = match path.parent() {
        Some(p) if p.as_os_str().is_empty() => Path::new("."),
        Some(p) => p,
        None => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "no parent folder",
            ));
        }
    };
    std::fs::create_dir_all(parent)?;
    let base = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("owner-control.json");
    let seq = WRITE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".{base}.{}.{seq}.tmp", std::process::id()));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600).custom_flags(UNIX_O_NOFOLLOW);
    }
    let mut f = opts.open(&tmp)?;
    let write_res = (|| -> io::Result<()> {
        writeln!(f, "{json}\n{:016x}", checksum(json.as_bytes()))?;
        f.sync_all()
    })();
    drop(f);
    if let Err(e) = write_res {
        remove_stray_tmp(&tmp);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        remove_stray_tmp(&tmp);
        return Err(e);
    }
    std::fs::File::open(parent)?.sync_all()
}

fn remove_stray_tmp(tmp: &Path) {
    if let Err(cleanup_err) = std::fs::remove_file(tmp) {
        tracing::debug!(
            ?cleanup_err,
            "failed to remove stray owner-control tmp file"
        );
    }
}

#[cfg(test)]
#[path = "owner_control_tests.rs"]
mod tests;

#[cfg(test)]
mod wave49_tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::AtomicU64;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "tickvault-owner-control-w49-{label}-{}-{n}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("create test dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn test_wave49_duplicate_request_id_with_slammed_gate_restores_open_gate() {
        let dir = TestDir::new("slammed");
        let path = dir.path().join("owner-control.json");
        let ctrl = OwnerControl::new();
        let t0 = 1_798_103_700_000_000_000_i64;
        assert_eq!(ctrl.load(&path, t0), LoadedDoc::Absent);
        let slot = ctrl.register_strategy("alpha").expect("slot");

        assert_eq!(
            ctrl.apply(&Action::Stop, "", t0),
            Err(Refusal::BadRequestId)
        );
        // Record "req-stop-1" in inner.doc.recent via Stop, then Resume with a
        // fresh request_id so the gate is OPEN while "req-stop-1" stays in recent.
        let stop = ctrl
            .apply(&Action::Stop, "req-stop-1", t0)
            .expect("initial stop");
        assert!(ctrl.is_stopped());
        ctrl.note_runtime(RuntimeReport {
            at_ist_ns: t0 + 1_000_000_000,
            seq: stop.seq,
            halt: RuntimeHalt::Owner,
            loss_limit_broken: false,
            open_positions: 0,
        });
        let resumed = ctrl
            .apply(
                &Action::Resume { seq: stop.seq },
                "req-resume-1",
                t0 + 2_000_000_000,
            )
            .expect("resume");
        assert!(!resumed.repeated);
        assert!(!ctrl.is_stopped());

        // Simulate concurrent pre-lock race: `recent_ids` does not yet contain
        // "req-stop-1", so `apply(Stop, "req-stop-1")` slams `all_gate = BLOCKED`
        // (`slammed_gate = true`) before seeing "req-stop-1" in `inner.doc.recent`
        // and restoring the open gate via `self.publish(&inner)`.
        ctrl.recent_ids.lock().expect("recent_ids").clear();
        let replay = ctrl
            .apply(&Action::Stop, "req-stop-1", t0 + 3_000_000_000)
            .expect("idempotent duplicate");
        assert!(replay.repeated);
        assert_eq!(replay.seq, resumed.seq);
        assert!(
            !ctrl.is_stopped(),
            "duplicate Stop must restore open gate via publish"
        );
        assert_eq!(
            ctrl.entry_block(Some(slot), t0 + 4_000_000_000),
            None,
            "entries must remain unblocked after idempotent duplicate"
        );
    }

    #[test]
    fn test_wave49_read_doc_rejects_directory_and_oversized_file() {
        let dir = TestDir::new("read-doc");

        // Directory path fails `!meta.file_type().is_file()`.
        let dir_res = read_doc(dir.path());
        assert!(
            matches!(dir_res, LoadedDoc::Unreadable(ref msg) if msg.contains("not a regular file")),
            "directory must be unreadable as non-regular file, got: {dir_res:?}"
        );

        // Oversized regular file (> MAX_FILE_BYTES) fails size cap check.
        let big_path = dir.path().join("oversized.json");
        let len = usize::try_from(MAX_FILE_BYTES + 1).expect("MAX_FILE_BYTES fits usize");
        std::fs::write(&big_path, vec![b'a'; len]).expect("write oversized file");
        let big_res = read_doc(&big_path);
        assert!(
            matches!(big_res, LoadedDoc::Unreadable(ref msg) if msg.contains("file too large")),
            "oversized file must be rejected, got: {big_res:?}"
        );
    }

    #[test]
    fn test_wave49_poisoned_inner_mutex_recovery_on_try_lock() {
        let dir = TestDir::new("poison");
        let path = dir.path().join("owner-control.json");
        let ctrl = Arc::new(OwnerControl::new());
        let t0 = 1_798_103_700_000_000_000_i64;
        assert_eq!(ctrl.load(&path, t0), LoadedDoc::Absent);

        // Start a CloseAll so both `stop.untold_seq` and an open `close` record exist.
        let close = ctrl
            .apply(&Action::CloseAll, "req-close-1", t0)
            .expect("close all");
        assert!(!ctrl.stop_told());
        assert_eq!(ctrl.close_pending(), Some(t0));

        // Poison `ctrl.inner` from a helper thread.
        let poisoner = Arc::clone(&ctrl);
        let handle = std::thread::spawn(move || {
            let _guard = poisoner.inner.lock().expect("acquire inner to poison");
            panic!("intentional poison for Wave 49 try_lock recovery test");
        });
        assert!(handle.join().is_err(), "poisoner thread must panic");
        assert!(ctrl.inner.is_poisoned());

        // Both `note_stop_told` and `finish_close` must recover via `TryLockError::Poisoned`.
        assert!(ctrl.note_stop_told(close.seq));
        assert!(ctrl.stop_told());
        assert!(ctrl.finish_close(t0, CloseOutcome::Flat, t0 + 1_000_000_000));
        assert_eq!(ctrl.close_pending(), None);
    }

    #[test]
    fn test_wave50_owner_control_checksum_exact_cap_version_saved_and_slam_dedup() {
        // 1. Exact FNV-1a 64-bit vectors kill `checksum` `^` -> `|`.
        assert_eq!(checksum(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(checksum(b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(checksum(b"hello"), 0xa430_d846_80aa_bd0b);

        let dir = TestDir::new("w50");
        let t0 = 1_798_103_700_000_000_000_i64;

        // 2. Valid file of EXACT size `MAX_FILE_BYTES` kills all 4 `>` -> `>=` / `==`
        //    mutants on `meta.len()` and `raw.len()` in `read_doc`.
        let exact_path = dir.path().join("exact-cap.json");
        let doc = ControlDoc {
            version: DOC_VERSION,
            seq: 7,
            ..ControlDoc::default()
        };
        let json = serde_json::to_string(&doc).expect("serialize ControlDoc");
        let mut payload = format!("{json}\n{:016x}", checksum(json.as_bytes()));
        let max_len = usize::try_from(MAX_FILE_BYTES).expect("MAX_FILE_BYTES fits usize");
        assert!(payload.len() < max_len);
        payload.push_str(&" ".repeat(max_len - payload.len()));
        assert_eq!(payload.len(), max_len);
        std::fs::write(&exact_path, payload.as_bytes()).expect("write exact-cap file");
        let loaded = read_doc(&exact_path);
        match loaded {
            LoadedDoc::Doc(got) => {
                assert_eq!(got.version, DOC_VERSION);
                assert_eq!(got.seq, 7);
            }
            other => panic!("exact MAX_FILE_BYTES doc must load cleanly, got: {other:?}"),
        }

        // 3. Unreadable file in `OwnerControl::load` sets `doc.version = DOC_VERSION`.
        let bad_path = dir.path().join("corrupt.json");
        std::fs::write(&bad_path, "not-json\n0000000000000000\n").expect("write corrupt");
        let ctrl_bad = OwnerControl::new();
        assert!(matches!(
            ctrl_bad.load(&bad_path, t0),
            LoadedDoc::Unreadable(_)
        ));
        let bad_snap = ctrl_bad.snapshot();
        assert_eq!(bad_snap.doc.version, DOC_VERSION);
        assert!(bad_snap.saved);

        // 4. `OwnerControl::apply` pre-lock gate slam (`r == request_id` vs `!=`),
        //    `snapshot().saved`, and repeated `apply().saved`.
        let state_path = dir.path().join("state.json");
        let ctrl = Arc::new(OwnerControl::new());
        assert_eq!(ctrl.load(&state_path, t0), LoadedDoc::Absent);
        assert!(ctrl.snapshot().saved);

        // Seed `recent_ids` with one entry ("req-1") while leaving `all_gate` unblocked.
        let paused = ctrl
            .apply(
                &Action::Pause {
                    recipe: "strat_alpha".to_owned(),
                },
                "req-1",
                t0,
            )
            .expect("pause");
        assert!(!paused.repeated);
        assert!(paused.saved);
        assert_ne!(ctrl.all_gate.load(Ordering::Acquire), BLOCKED);

        // Hold `inner` lock while a second thread applies `Action::Stop` with a NEW
        // `request_id = "req-2"`: with `r == request_id`, `already_seen` is false so
        // `all_gate` slams to `BLOCKED` immediately BEFORE waiting on `self.lock()`.
        // Under the `!=` mutant, `"req-1" != "req-2"` is true, so `all_gate` would NOT slam.
        let guard = ctrl.lock();
        let ctrl_t = Arc::clone(&ctrl);
        let handle =
            std::thread::spawn(move || ctrl_t.apply(&Action::Stop, "req-2", t0 + 1_000_000_000));
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(100);
        let mut slammed = false;
        while std::time::Instant::now() < deadline {
            if ctrl.all_gate.load(Ordering::Acquire) == BLOCKED {
                slammed = true;
                break;
            }
            std::thread::yield_now();
        }
        drop(guard);
        let applied = handle
            .join()
            .expect("apply thread must not panic")
            .expect("stop must apply");
        assert!(
            slammed,
            "new Stop request_id must slam all_gate before acquiring inner lock"
        );
        assert!(!applied.repeated);
        assert!(applied.saved);

        // Repeated request returns `repeated: true, saved: true` (kills `delete !` on saved).
        let repeated = ctrl
            .apply(&Action::Stop, "req-2", t0 + 2_000_000_000)
            .expect("repeated stop");
        assert!(repeated.repeated);
        assert!(repeated.saved);
        assert!(ctrl.snapshot().saved);
    }
}
