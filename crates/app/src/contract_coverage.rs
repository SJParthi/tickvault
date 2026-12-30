//! The day's option contracts by name: which ones the app chose, which ones
//! reached a socket, and when.
//!
//! # Why
//!
//! The late attach logs counts ("placed 141, unplaced 263") and keeps the
//! names only in memory. A contract that was never subscribed leaves no tick
//! and no candle, so weeks later it reads exactly like a contract that did not
//! trade, and a restart loses even the in-memory list. This file is the day's
//! own record, the option half of what `xverify_day_record` keeps for the spot
//! instruments. The daily coverage report ([`crate::coverage_report`]) reads
//! it.
//!
//! # Shape
//!
//! `data/instrument-cache/contract-coverage-<YYYY-MM-DD>.json`, one file per
//! IST day, kept [`KEEP_DAYS`] days. Every contract is keyed
//! `(security_id, segment)` (I-P1-11) and carries a [`SentState`] and the
//! first IST second this app had it on a socket that day.
//!
//! # Across a restart
//!
//! The file an earlier process left is read once, when this process first
//! notes the day, and every save merges onto that copy ([`merge_restart`]):
//! the earlier first second wins, this process's state wins, and a contract
//! the earlier process had on a socket and this one does not is kept as
//! `dropped` (it has data for part of the day only).
//!
//! # Cost
//!
//! Cold, on the late-attach task: [`note_attempt`] is O(selection + sent) once
//! per attach attempt until the attach finishes. The file is written twice per
//! process (the first dial and the finish), O(n log n) for the sorted entries,
//! through `off_worker`. Never per tick, never on the frame drain.
//!
//! # Honest limits
//!
//! - The first second is when the attach saw the contract queued to a socket,
//!   accurate to one attach attempt (seconds before the open, up to a minute
//!   after it), not the second the vendor accepted it.
//! - "Sent" is not "delivered". A contract the vendor silently ignored reads
//!   as subscribed here; the report catches it as `nothing_received`.
//! - A process that never finished its attach leaves the state of its last
//!   save, marked `finished = false`, and the report says so.
//! - Backup copies are not in this record: they are second copies of
//!   contracts already listed.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::NaiveDate;
use tracing::{error, info};

use tickvault_common::constants::STOCK_OPTION_ATM_STRIKES_EACH_SIDE;
use tickvault_common::error_code::ErrorCode;
use tickvault_common::types::{ExchangeSegment, SecurityId};
use tickvault_core::websocket::pool_supervisor::SubscribeInstrument;

use crate::dhan_contract_universe::ContractSelection;
use crate::xverify_day_record::{DAY_RECORD_DIR, ist_date_now, ist_secs_of_day_now};

/// `(security_id, segment byte)`, the key the attach itself uses.
pub type CoverageKey = (SecurityId, u8);

const FILE_PREFIX: &str = "contract-coverage-";
const FILE_SUFFIX: &str = ".json";

/// Days a file is kept, the same as the spot day record.
pub const KEEP_DAYS: i64 = 10;

/// The most contracts one day's file holds. The main feed carries 25,000; a
/// restart on moved prices can add a second set of strikes. A key past it is
/// refused and the file is marked incomplete.
pub const MAX_CONTRACTS: usize = 50_000;

/// The largest file the reader accepts (an entry is under 90 bytes).
const READ_CAP_BYTES: u64 = 8 * 1024 * 1024;

/// Counter: contracts chosen for the day that were not on a socket when the
/// late attach finished, by `reason` (`not_sent`, `unanswered`). Moved once
/// per finish. Local `/metrics` only until the owner adds it to the existing
/// subscription-gap page (noise lock §2.10).
pub const NOT_SUBSCRIBED_COUNTER: &str = "tv_dhan_contract_not_subscribed_total";

/// Every `reason` of [`NOT_SUBSCRIBED_COUNTER`].
const NOT_SUBSCRIBED_REASONS: [&str; 2] = ["not_sent", "unanswered"];

/// Most names one finish line lists. The file has every name.
const NAMED_IN_LOG: usize = 20;

/// What happened to one chosen contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SentState {
    /// Queued to a socket, and no refusal came back.
    Sent,
    /// Queued to a socket that had not answered when the attach finished.
    Unanswered,
    /// Chosen, never queued to any socket.
    NotSent,
    /// On a socket earlier today, not on one of the latest process's.
    Dropped,
}

/// One contract of the day.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContractEntry {
    /// What happened to it.
    pub state: SentState,
    /// First IST second of the day it was queued to a socket.
    pub first_secs: Option<u32>,
}

/// How the day's choice fitted the room on the sockets. A strike cut for lack
/// of room is in no selection, so it is in no [`ContractEntry`] either: until
/// 2026-12-24 a day with cut strikes could read as whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RoomUse {
    /// Strikes kept on each side of the money; `None` when no stock window was
    /// applied (no stock had a price, or not one strike of each fitted).
    pub strikes_each_side: Option<usize>,
    /// Contracts left out because not even the narrowest window fitted.
    pub dropped: usize,
}

impl RoomUse {
    /// What `selection` says; `None` for an empty one (an unreadable file).
    #[must_use]
    pub fn of(selection: &ContractSelection) -> Option<Self> {
        if selection.instruments.is_empty() && selection.dropped_for_capacity == 0 {
            return None;
        }
        Some(Self {
            strikes_each_side: (selection.atm_window_reason == "applied")
                .then_some(selection.atm_window_used),
            dropped: selection.dropped_for_capacity,
        })
    }

    /// Whether authorised contracts were left out for lack of room.
    #[must_use]
    pub fn is_cut(self) -> bool {
        self.dropped > 0
            || self
                .strikes_each_side
                .is_some_and(|kept| kept < STOCK_OPTION_ATM_STRIKES_EACH_SIDE)
    }
}

/// One day's contracts, in memory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContractDayRecord {
    /// The IST day it describes.
    pub date_ist: NaiveDate,
    /// The latest process finished its attach. `false` means the states are
    /// those of an attach still running or cut short.
    pub finished: bool,
    /// The finish saw a readable selection. `false`: the contract file could
    /// not be read on the last attempt, so an earlier selection stands in.
    pub selection_known: bool,
    /// No contract was refused for room and no earlier file was unreadable.
    pub complete: bool,
    /// How the latest selection fitted the sockets; `None` when not recorded
    /// (a file written before 2026-12-24, or no selection was read).
    pub room: Option<RoomUse>,
    entries: HashMap<CoverageKey, ContractEntry>,
}

impl ContractDayRecord {
    /// An empty record for `date_ist`.
    #[must_use]
    pub fn new(date_ist: NaiveDate) -> Self {
        Self {
            date_ist,
            finished: false,
            selection_known: true,
            complete: true,
            room: None,
            entries: HashMap::new(),
        }
    }

    /// Adds or replaces one contract. A new key past [`MAX_CONTRACTS`] is
    /// refused and marks the record incomplete.
    pub fn insert(&mut self, key: CoverageKey, entry: ContractEntry) {
        if self.entries.len() >= MAX_CONTRACTS && !self.entries.contains_key(&key) {
            self.complete = false;
            return;
        }
        self.entries.insert(key, entry);
    }

    /// The contract under `key`.
    #[must_use]
    pub fn get(&self, key: CoverageKey) -> Option<ContractEntry> {
        self.entries.get(&key).copied()
    }

    /// Contracts recorded.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether nothing is recorded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Every contract, sorted by `(segment, security_id)` so nothing built
    /// from it depends on hash order. O(n log n), cold.
    #[must_use]
    pub fn sorted(&self) -> Vec<(CoverageKey, ContractEntry)> {
        let mut out: Vec<_> = self.entries.iter().map(|(k, e)| (*k, *e)).collect();
        out.sort_unstable_by_key(|((id, segment), _)| (*segment, *id));
        out
    }
}

/// `current` (this process) laid over `earlier` (what the day's file held when
/// this process first noted the day). See the module header. A contract only
/// the earlier process chose and never sent is left out: this process chose
/// again on newer prices and did not want it. Pure, O(earlier + current).
#[must_use]
pub fn merge_restart(
    earlier: &ContractDayRecord,
    current: &ContractDayRecord,
) -> ContractDayRecord {
    let mut out = current.clone();
    out.complete &= earlier.complete;
    out.room = out.room.or(earlier.room);
    for (key, before) in earlier.sorted() {
        match out.entries.get_mut(&key) {
            Some(now) => {
                now.first_secs = match (now.first_secs, before.first_secs) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                };
                if now.state == SentState::NotSent && before.first_secs.is_some() {
                    now.state = SentState::Dropped;
                }
            }
            None if before.first_secs.is_some() => out.insert(
                key,
                ContractEntry {
                    state: SentState::Dropped,
                    first_secs: before.first_secs,
                },
            ),
            None => {}
        }
    }
    out
}

/// This process's running view of one day.
struct Tracker {
    date_ist: NaiveDate,
    /// What the day's file held before this process touched it.
    earlier: ContractDayRecord,
    /// The latest selection that was not empty.
    chosen: Vec<CoverageKey>,
    /// How that selection fitted the sockets.
    room: Option<RoomUse>,
    /// Contracts now marked sent, with the second each was first seen sent.
    first: HashMap<CoverageKey, u32>,
    unanswered: HashSet<CoverageKey>,
    selection_known: bool,
    finished: bool,
    saved: bool,
    /// Monotonic revision bumped on every mutation so an out-of-lock `save`
    /// only marks `saved = true` when no newer mutation or day rollover raced.
    version: u64,
}

impl Tracker {
    fn new(date_ist: NaiveDate, earlier: ContractDayRecord) -> Self {
        Self {
            date_ist,
            earlier,
            chosen: Vec::new(),
            room: None,
            first: HashMap::new(),
            unanswered: HashSet::new(),
            selection_known: true,
            finished: false,
            saved: false,
            version: 0,
        }
    }

    /// Takes one attach attempt: the selection it made and every contract
    /// marked sent so far. A contract the socket gave back is forgotten, so
    /// its later re-send gets its own second. O(selection + sent).
    fn note<S: std::hash::BuildHasher>(
        &mut self,
        selection: &ContractSelection,
        sent: &HashSet<CoverageKey, S>,
        secs_of_day: u32,
    ) {
        self.selection_known = !selection.instruments.is_empty();
        if self.selection_known {
            self.chosen = selection.instruments.iter().map(key_of).collect();
        }
        self.room = RoomUse::of(selection).or(self.room);
        self.first.retain(|key, _| sent.contains(key));
        for key in sent {
            self.first.entry(*key).or_insert(secs_of_day);
        }
    }

    /// The day's record as this process and the ones before it left it.
    fn record(&self) -> ContractDayRecord {
        let mut current = ContractDayRecord::new(self.date_ist);
        current.finished = self.finished;
        current.selection_known = self.selection_known;
        current.room = self.room;
        for (key, secs) in &self.first {
            let state = if self.unanswered.contains(key) {
                SentState::Unanswered
            } else {
                SentState::Sent
            };
            current.insert(
                *key,
                ContractEntry {
                    state,
                    first_secs: Some(*secs),
                },
            );
        }
        for key in &self.chosen {
            if !self.first.contains_key(key) {
                current.insert(
                    *key,
                    ContractEntry {
                        state: SentState::NotSent,
                        first_secs: None,
                    },
                );
            }
        }
        merge_restart(&self.earlier, &current)
    }
}

/// The one tracker of this process. Taken by the late attach (once per
/// attempt) and by the daily report, never on the frame drain.
static TRACKER: Mutex<Option<Tracker>> = Mutex::new(None);

/// Serializes disk `save()` writes without holding [`TRACKER`] across disk I/O.
/// Strict lock order: `PERSIST_LOCK -> TRACKER` (never acquire `PERSIST_LOCK`
/// while holding `TRACKER`).
static PERSIST_LOCK: Mutex<()> = Mutex::new(());

fn key_of(instrument: &SubscribeInstrument) -> CoverageKey {
    (instrument.security_id, instrument.segment.binary_code())
}

/// Whether a process may still start recording the day at `(date_ist,
/// secs_of_day)`: true through Choice B MCX persist end
/// (`mcx_persist_end_secs_of_day_ist(date_ist)` — `23:34 IST` US-DST summer /
/// `23:59 IST` winter), so `15:53` weekday deploys and evening restarts keep
/// writing and merging `contract-coverage-<date>.json`. (A process already
/// recording may still finish later.) Pure, O(1).
#[must_use]
pub fn inside_session_day_at(date_ist: NaiveDate, secs_of_day: u32) -> bool {
    secs_of_day < tickvault_common::market_hours::effective_session_persist_end_secs_ist(date_ist)
}

/// Registers the counter at 0 for both reasons.
pub fn pre_register_contract_coverage_metrics() {
    for reason in NOT_SUBSCRIBED_REASONS {
        metrics::counter!(NOT_SUBSCRIBED_COUNTER, "reason" => reason).increment(0);
    }
}

/// Notes one late-attach attempt once contracts are dialed. The first one of
/// the day is written to disk at once, so a crash before the finish still
/// leaves names. O(selection + sent), cold.
pub fn note_attempt<S: std::hash::BuildHasher>(
    selection: &ContractSelection,
    sent: &HashSet<CoverageKey, S>,
) {
    note_in(
        Path::new(DAY_RECORD_DIR),
        ist_date_now(),
        ist_secs_of_day_now(),
        selection,
        sent,
        None,
    );
}

/// Notes the end of the late attach, writes the day's file, and names what is
/// missing. `unanswered` are contracts queued to a socket that never replied.
/// O(selection + sent), cold, once per attach.
pub fn note_finished<S: std::hash::BuildHasher>(
    selection: &ContractSelection,
    sent: &HashSet<CoverageKey, S>,
    unanswered: &HashSet<CoverageKey>,
) {
    note_in(
        Path::new(DAY_RECORD_DIR),
        ist_date_now(),
        ist_secs_of_day_now(),
        selection,
        sent,
        Some(unanswered),
    );
}

struct NoteHooks<L, P> {
    load_earlier: L,
    persist: P,
}

fn note_in<S: std::hash::BuildHasher>(
    base: &Path,
    date_ist: NaiveDate,
    secs_of_day: u32,
    selection: &ContractSelection,
    sent: &HashSet<CoverageKey, S>,
    finish: Option<&HashSet<CoverageKey>>,
) {
    note_in_with(
        base,
        date_ist,
        secs_of_day,
        selection,
        sent,
        finish,
        NoteHooks {
            load_earlier: earlier_record,
            persist: save,
        },
    );
}

fn note_in_with<S, L, P>(
    base: &Path,
    date_ist: NaiveDate,
    secs_of_day: u32,
    selection: &ContractSelection,
    sent: &HashSet<CoverageKey, S>,
    finish: Option<&HashSet<CoverageKey>>,
    hooks: NoteHooks<L, P>,
) where
    S: std::hash::BuildHasher,
    L: FnOnce(&Path, NaiveDate) -> ContractDayRecord,
    P: FnOnce(&Path, &ContractDayRecord) -> bool,
{
    let mut slot = TRACKER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if slot.as_ref().is_some_and(|t| t.date_ist > date_ist) {
        return;
    }
    if slot.as_ref().is_none_or(|t| t.date_ist < date_ist) {
        if !inside_session_day_at(date_ist, secs_of_day) {
            return;
        }
        // Release TRACKER before reading any prior process's record from disk.
        drop(slot);
        let earlier = (hooks.load_earlier)(base, date_ist);
        slot = TRACKER
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slot.as_ref().is_some_and(|t| t.date_ist > date_ist) {
            return;
        }
        if slot.as_ref().is_none_or(|t| t.date_ist < date_ist) {
            *slot = Some(Tracker::new(date_ist, earlier));
        }
    }
    let Some(tracker) = slot.as_mut() else {
        return;
    };
    tracker.note(selection, sent, secs_of_day);
    if let Some(unanswered) = finish {
        tracker.unanswered.clone_from(unanswered);
        tracker.finished = true;
    }
    tracker.version = tracker.version.wrapping_add(1);
    if finish.is_none() && tracker.saved {
        return;
    }
    tracker.saved = false;
    drop(slot);

    let persist_guard = PERSIST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let snapshot = {
        let slot = TRACKER
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        slot.as_ref()
            .filter(|t| t.date_ist == date_ist && (finish.is_some() || !t.saved))
            .map(|t| (t.version, t.record()))
    };
    let Some((written_version, record)) = snapshot else {
        return;
    };

    if (hooks.persist)(base, &record) {
        let mut slot = TRACKER
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(tracker) = slot.as_mut()
            && tracker.date_ist == date_ist
            && tracker.version == written_version
        {
            tracker.saved = true;
        }
    }
    drop(persist_guard);
    if finish.is_some() {
        report_finish(&record);
    }
}

/// What an earlier process left for the day. An unreadable file is reported
/// and gives an empty record marked incomplete, so the report cannot read the
/// day as whole.
fn earlier_record(base: &Path, date_ist: NaiveDate) -> ContractDayRecord {
    match tickvault_storage::off_worker::off_worker(|| read_in(base, date_ist)) {
        Ok(found) => found.unwrap_or_else(|| ContractDayRecord::new(date_ist)),
        Err(err) => {
            error!(
                code = ErrorCode::WsGapSubscriptionBatching.code_str(),
                source = "contract_coverage_read",
                date = %date_ist,
                %err,
                "contract coverage: the file an earlier start left for today cannot be read — \
                 today's coverage report will read partial"
            );
            let mut record = ContractDayRecord::new(date_ist);
            record.complete = false;
            record
        }
    }
}

/// Writes `record`; `false` when it could not be written (reported).
fn save(base: &Path, record: &ContractDayRecord) -> bool {
    match tickvault_storage::off_worker::off_worker(|| write_in(base, record)) {
        Ok(()) => true,
        Err(err) => {
            error!(
                code = ErrorCode::WsGapSubscriptionBatching.code_str(),
                source = "contract_coverage_write",
                date = %record.date_ist,
                contracts = record.len(),
                %err,
                "contract coverage: today's list of chosen and subscribed contracts was not \
                 written — a restart today loses it"
            );
            false
        }
    }
}

/// Counts and names what the finished attach left without a socket.
fn report_finish(record: &ContractDayRecord) {
    let missing: Vec<(CoverageKey, SentState)> = record
        .sorted()
        .into_iter()
        .filter(|(_, e)| matches!(e.state, SentState::NotSent | SentState::Unanswered))
        .map(|(key, e)| (key, e.state))
        .collect();
    let unanswered = missing
        .iter()
        .filter(|(_, state)| *state == SentState::Unanswered)
        .count();
    let not_sent = missing.len().saturating_sub(unanswered);
    for (reason, count) in [("not_sent", not_sent), ("unanswered", unanswered)] {
        metrics::counter!(NOT_SUBSCRIBED_COUNTER, "reason" => reason)
            .increment(u64::try_from(count).unwrap_or(u64::MAX));
    }
    if missing.is_empty() {
        info!(
            contracts = record.len(),
            "contract coverage: every chosen contract is on a socket"
        );
        return;
    }
    let names = crate::contract_underlying_map::global_contract_underlying_map().label_snapshot();
    let sample: Vec<String> = missing
        .iter()
        .take(NAMED_IN_LOG)
        .map(|((id, segment), _)| {
            ExchangeSegment::from_byte(*segment)
                .and_then(|s| names.get(&(*id, s)))
                .map_or_else(|| format!("id {id}"), |name| name.to_string())
        })
        .collect();
    error!(
        code = ErrorCode::WsGapSubscriptionBatching.code_str(),
        source = "contracts_not_subscribed",
        chosen_or_sent = record.len(),
        not_sent,
        unanswered,
        first_names = %sample.join(", "),
        "contract coverage: chosen contracts are NOT on any socket and record nothing today; \
         every name is in data/instrument-cache/contract-coverage-<date>.json"
    );
}

/// The day's record: this process's own view when it noted that day (saved
/// first, so the file agrees), else the file. `Ok(None)` when no process
/// recorded the day.
///
/// # Errors
/// The file exists and cannot be trusted.
pub fn read_contract_day_record(date_ist: NaiveDate) -> std::io::Result<Option<ContractDayRecord>> {
    read_day_in(Path::new(DAY_RECORD_DIR), date_ist)
}

fn read_day_in(base: &Path, date_ist: NaiveDate) -> std::io::Result<Option<ContractDayRecord>> {
    let persist_guard = PERSIST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let live = {
        let guard = TRACKER
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .as_ref()
            .filter(|t| t.date_ist == date_ist)
            .map(Tracker::record)
    };
    if let Some(record) = live {
        let _written = save(base, &record);
        return Ok(Some(record));
    }
    drop(persist_guard);
    tickvault_storage::off_worker::off_worker(|| read_in(base, date_ist))
}

// ---------------------------------------------------------------------------
// The file
// ---------------------------------------------------------------------------

#[derive(serde::Serialize, serde::Deserialize)]
struct DayFile {
    date_ist: String,
    finished: bool,
    selection_known: bool,
    complete: bool,
    #[serde(default)]
    room: Option<RoomUse>,
    contracts: Vec<FileEntry>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct FileEntry {
    security_id: SecurityId,
    segment: u8,
    state: SentState,
    first_secs_of_day: Option<u32>,
}

fn invalid(reason: &'static str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, reason)
}

fn read_in(base: &Path, date_ist: NaiveDate) -> std::io::Result<Option<ContractDayRecord>> {
    let path = dated_path(base, FILE_PREFIX, date_ist, FILE_SUFFIX);
    let Some(bytes) = read_bounded(&path, READ_CAP_BYTES)? else {
        return Ok(None);
    };
    let file: DayFile = serde_json::from_slice(&bytes)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    if file.date_ist != date_ist.to_string() {
        return Err(invalid("contract coverage file names another day"));
    }
    if file.contracts.len() > MAX_CONTRACTS {
        return Err(invalid("contract coverage file holds too many contracts"));
    }
    let mut record = ContractDayRecord::new(date_ist);
    record.finished = file.finished;
    record.selection_known = file.selection_known;
    record.complete = file.complete;
    record.room = file.room;
    for entry in file.contracts {
        let sound_second = entry.first_secs_of_day.is_none_or(|s| s < 86_400);
        if ExchangeSegment::from_byte(entry.segment).is_none() || !sound_second {
            return Err(invalid("contract coverage file holds an invalid contract"));
        }
        let fresh = record
            .entries
            .insert(
                (entry.security_id, entry.segment),
                ContractEntry {
                    state: entry.state,
                    first_secs: entry.first_secs_of_day,
                },
            )
            .is_none();
        if !fresh {
            return Err(invalid("contract coverage file holds a contract twice"));
        }
    }
    Ok(Some(record))
}

fn write_in(base: &Path, record: &ContractDayRecord) -> std::io::Result<()> {
    let file = DayFile {
        date_ist: record.date_ist.to_string(),
        finished: record.finished,
        selection_known: record.selection_known,
        complete: record.complete,
        room: record.room,
        contracts: record
            .sorted()
            .into_iter()
            .map(|((security_id, segment), entry)| FileEntry {
                security_id,
                segment,
                state: entry.state,
                first_secs_of_day: entry.first_secs,
            })
            .collect(),
    };
    let bytes = serde_json::to_vec(&file).map_err(std::io::Error::other)?;
    let path = dated_path(base, FILE_PREFIX, record.date_ist, FILE_SUFFIX);
    write_atomic(&path, &bytes)?;
    sweep_dated(base, FILE_PREFIX, FILE_SUFFIX, record.date_ist, KEEP_DAYS);
    Ok(())
}

/// `<base>/<prefix><YYYY-MM-DD><suffix>`.
pub(crate) fn dated_path(base: &Path, prefix: &str, date_ist: NaiveDate, suffix: &str) -> PathBuf {
    base.join(format!("{prefix}{date_ist}{suffix}"))
}

/// The whole file, `None` when it does not exist, an error past `cap` bytes.
pub(crate) fn read_bounded(path: &Path, cap: u64) -> std::io::Result<Option<Vec<u8>>> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let mut bytes = Vec::with_capacity(8 * 1024);
    file.take(cap.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > cap {
        return Err(invalid("file is over its size limit"));
    }
    Ok(Some(bytes))
}

/// Temp file, `sync_all`, `rename`, folder sync: a reader sees the old file or
/// the new one, never a torn one.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    static ATOMIC_TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let base = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(base)?;
    let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".tmp.{}.{seq}", std::process::id()));
    let tmp = PathBuf::from(tmp);
    let written = std::fs::File::create(&tmp)
        .and_then(|mut file| {
            file.write_all(bytes)?;
            file.sync_all()
        })
        .and_then(|()| std::fs::rename(&tmp, path));
    if let Err(err) = written {
        // Best effort: the next write replaces a leftover temp file.
        let _removed = std::fs::remove_file(&tmp);
        return Err(err);
    }
    // Best effort: the rename already happened.
    let _synced = std::fs::File::open(base).and_then(|dir| dir.sync_all());
    Ok(())
}

/// Removes `<prefix><date><suffix>` files dated more than `keep_days` before
/// `date_ist`. Any other name is left alone. O(files in `base`).
pub(crate) fn sweep_dated(
    base: &Path,
    prefix: &str,
    suffix: &str,
    date_ist: NaiveDate,
    keep_days: i64,
) {
    let Some(cutoff) =
        chrono::TimeDelta::try_days(keep_days).and_then(|keep| date_ist.checked_sub_signed(keep))
    else {
        return;
    };
    for (day, path) in dated_files(base, prefix, suffix) {
        if day < cutoff {
            let _removed = std::fs::remove_file(path);
        }
    }
}

/// Every `<prefix><YYYY-MM-DD><suffix>` file in `base`, oldest first.
pub(crate) fn dated_files(base: &Path, prefix: &str, suffix: &str) -> Vec<(NaiveDate, PathBuf)> {
    let Ok(entries) = std::fs::read_dir(base) else {
        return Vec::new();
    };
    let mut out: Vec<(NaiveDate, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let day = name
                .to_str()?
                .strip_prefix(prefix)?
                .strip_suffix(suffix)?
                .parse::<NaiveDate>()
                .ok()?;
            Some((day, entry.path()))
        })
        .collect();
    out.sort();
    out
}

#[cfg(test)]
#[path = "contract_coverage_tests.rs"]
mod tests;
