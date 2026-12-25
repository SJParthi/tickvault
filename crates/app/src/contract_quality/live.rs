//! Where every instrument is, every few seconds: the socket record the evening
//! mark reads, the live map the entry gate reads, and the strategy's own
//! instruments checked against it.
//!
//! One task, off the price path. A poll with nothing changed costs two short
//! locks and a pass over 32 sockets. After a dial, a top-up or a new backup
//! set it copies the whole assignment once, O(instruments).

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use chrono::NaiveDate;
use tickvault_common::constants::EXCHANGE_SEGMENT_IDX_I;
use tickvault_common::contract_quality_config::ContractQualityConfig;
use tickvault_common::error_code::ErrorCode;
use tickvault_common::feed::Feed;
use tickvault_common::feed_health::FeedHealthRegistry;
use tickvault_storage::off_worker::off_worker;
use tracing::{info, warn};

use super::ContractKey;
use super::gate::{LiveMap, LiveSpot, QualityGate, SocketsNow};
use super::needs::{NeedCheck, Needed, check_needed, needed_now};
use super::quiet::{QuietNow, live_quiet_book};
use super::socket_log::{
    ALIVE_EVERY_SECS, Assignment, BackupNow, SOCKET_LOG_DIR, SeenNow, WrittenState, again_line,
    alive_line, append_socket_log, process_line, sweep_socket_logs,
};
use crate::subscribe_reconcile::SubscribeReconcile;
use crate::trade_safety::ist_day_of_ist_nanos;

/// Seconds between two polls.
pub const POLL_SECS: u64 = 5;

/// Polls between two looks at the strategy's quiet instruments.
const POLLS_PER_QUIET_LOOK: u32 = 12;

/// The strategy's instruments are judged from five minutes before the session open.
const NEEDS_PREOPEN_SECS: u32 = 300;

/// Whether `secs` falls within `[open - 5 min, close)` for any active session
/// window on this day. Pure.
pub(super) const fn needs_window_contains(
    secs: u32,
    session_windows: super::gate::DaySessionWindows,
) -> bool {
    session_windows.contains_with_preopen(secs, NEEDS_PREOPEN_SECS)
}

/// Names one log line carries.
const NAMED_IN_LOG: usize = 20;

static BOOK: Mutex<Weak<SubscribeReconcile>> = Mutex::new(Weak::new());

/// The live lane says which book holds its subscriptions. Called once per
/// lane start.
pub fn watch_book(book: &Arc<SubscribeReconcile>) {
    *BOOK.lock().unwrap_or_else(PoisonError::into_inner) = Arc::downgrade(book);
}

/// The book of the running lane, `None` while there is none. One short lock.
// TEST-EXEMPT: covered by test_watch_book_is_dropped_with_its_lane.
pub(crate) fn watched_book() -> Option<Arc<SubscribeReconcile>> {
    BOOK.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .upgrade()
}

/// The names of the first few keys, for one log line.
#[must_use]
pub fn name_keys(keys: &[ContractKey]) -> String {
    let labels = tickvault_storage::candle_contract_labels::candle_contract_labels();
    let mut out: Vec<String> = keys
        .iter()
        .take(NAMED_IN_LOG)
        .map(|&(id, segment)| {
            let segment = tickvault_common::segment::segment_code_to_str(segment);
            i64::try_from(id)
                .ok()
                .and_then(|id| labels.get(&(id, segment)))
                .map_or_else(|| format!("{segment}:{id}"), |name| name.to_string())
        })
        .collect();
    if keys.len() > NAMED_IN_LOG {
        out.push(format!("and {} more", keys.len() - NAMED_IN_LOG));
    }
    out.join(", ")
}

/// What one poll reads from the rest of the app.
struct PollInputs {
    now_ist_ns: i64,
    now: Instant,
    book: Option<Arc<SubscribeReconcile>>,
    backup: Vec<ContractKey>,
    connected: SocketsNow,
    /// Where the feeds screens read how many instruments are listened to.
    feed_health: Option<Arc<FeedHealthRegistry>>,
}

/// Tells the feeds screens how many instruments the live connections were asked
/// for: everything but the indices, then the indices. Until 2026-12-24 nothing
/// did, and they showed 0 all day. O(instruments), only when the set moved.
fn publish_subscribed(contracts: &[Assignment], feed_health: &FeedHealthRegistry) {
    let count = |n: usize| u64::try_from(n).unwrap_or(u64::MAX);
    let indices = contracts
        .iter()
        .filter(|a| a.key.1 == EXCHANGE_SEGMENT_IDX_I)
        .count();
    feed_health.set_subscribed(Feed::Dhan, count(contracts.len() - indices), count(indices));
}

/// The poll's memory.
struct Poller {
    config: ContractQualityConfig,
    dir: PathBuf,
    gate: &'static QualityGate,
    written: WrittenState,
    /// The day whose file holds everything in `written`.
    begun: Option<NaiveDate>,
    /// The day of the last poll.
    record_day: Option<NaiveDate>,
    /// Whether this process ever wrote a line.
    announced: bool,
    /// When this process last wrote that it is running.
    alive_at: u32,
    previous_secs: u32,
    /// Which book `epoch` belongs to.
    book_at: usize,
    epoch: Option<u64>,
    contracts: Vec<Assignment>,
    backup: BackupNow,
    live: Arc<LiveMap>,
    write_failing: bool,
}

impl Poller {
    fn new(config: ContractQualityConfig, dir: PathBuf, gate: &'static QualityGate) -> Self {
        Self {
            config,
            dir,
            gate,
            written: WrittenState::default(),
            begun: None,
            record_day: None,
            announced: false,
            alive_at: 0,
            previous_secs: 0,
            book_at: 0,
            epoch: None,
            contracts: Vec::new(),
            backup: BackupNow::default(),
            live: Arc::default(),
            write_failing: false,
        }
    }

    /// Reads the book when it moved. Returns whether anything changed.
    fn refresh(&mut self, inputs: &PollInputs, secs: u32) -> bool {
        let mut moved = false;
        let at = inputs.book.as_ref().map_or(0, |b| Arc::as_ptr(b) as usize);
        if at != self.book_at {
            self.book_at = at;
            self.epoch = None;
            self.contracts.clear();
            moved = true;
        }
        if let Some((epoch, all)) = inputs
            .book
            .as_ref()
            .and_then(|b| b.assignments_if_moved(self.epoch))
        {
            self.epoch = Some(epoch);
            self.contracts = all
                .iter()
                .map(|a| {
                    let age = inputs
                        .now
                        .saturating_duration_since(a.recorded_at)
                        .as_secs();
                    Assignment {
                        key: (a.instrument.security_id, a.instrument.segment.binary_code()),
                        slot: a.wire_slot,
                        from: secs.saturating_sub(u32::try_from(age).unwrap_or(u32::MAX)),
                    }
                })
                .collect();
            moved = true;
        }
        // The backup copies ride the socket that carries the index spots.
        let backup = BackupNow {
            slot: self
                .contracts
                .iter()
                .find(|a| a.key.1 == EXCHANGE_SEGMENT_IDX_I)
                .and_then(|a| a.slot),
            keys: if self.contracts.is_empty() {
                BTreeSet::new()
            } else {
                inputs.backup.iter().copied().collect()
            },
        };
        if backup != self.backup {
            self.backup = backup;
            moved = true;
        }
        moved
    }

    /// One poll.
    fn poll(&mut self, inputs: &PollInputs) {
        let secs = super::secs_of_day(inputs.now_ist_ns);
        if self.refresh(inputs, secs) {
            if let Some(feed_health) = &inputs.feed_health {
                publish_subscribed(&self.contracts, feed_health);
            }
            let live: LiveMap = self
                .contracts
                .iter()
                .map(|a| {
                    let spot = LiveSpot {
                        primary: a.slot,
                        backup: self
                            .backup
                            .slot
                            .filter(|_| self.backup.keys.contains(&a.key)),
                    };
                    (a.key, spot)
                })
                .collect();
            self.live = Arc::new(live);
            self.gate.publish_live(Arc::clone(&self.live));
        }
        self.gate.note_live_checked(inputs.now_ist_ns);
        if self.config.report_enabled {
            self.write_record(inputs, secs);
        }
        self.previous_secs = secs;
    }

    /// Appends what changed to the day's socket record.
    fn write_record(&mut self, inputs: &PollInputs, secs: u32) {
        let day = ist_day_of_ist_nanos(inputs.now_ist_ns);
        let Some(date) = tickvault_storage::ltt_correction::ist_day_date(day) else {
            return;
        };
        if self.record_day.is_some_and(|d| d != date) {
            // Held over midnight: on the new day from its first second.
            self.contracts.iter_mut().for_each(|a| a.from = 0);
            self.previous_secs = 0;
            self.alive_at = 0;
        }
        self.record_day = Some(date);
        let mut text = String::new();
        let mut says_alive = false;
        if self.begun != Some(date) {
            self.written = WrittenState::default();
            // An empty line first: a line the last process tore stays alone.
            text.push('\n');
            let first = if self.announced {
                again_line(secs)
            } else {
                process_line(secs)
            };
            text += &first;
            says_alive = true;
        } else if secs.saturating_sub(self.alive_at) >= ALIVE_EVERY_SECS {
            text += &alive_line(secs);
            says_alive = true;
        }
        let down: BTreeSet<u8> = self
            .contracts
            .iter()
            .filter_map(|a| a.slot)
            .filter(|s| !inputs.connected.delivering(Some(*s)))
            .collect();
        text += &self.written.lines_for(SeenNow {
            secs,
            previous_secs: self.previous_secs.min(secs),
            contracts: &self.contracts,
            backup: &self.backup,
            down: &down,
        });
        if text.is_empty() {
            return;
        }
        let new_day = self.begun != Some(date);
        let dir = &self.dir;
        let result = off_worker(|| {
            if new_day {
                sweep_socket_logs(dir, date);
            }
            append_socket_log(dir, date, &text)
        });
        match result {
            Ok(()) => {
                self.begun = Some(date);
                self.announced = true;
                if says_alive {
                    self.alive_at = secs;
                }
                self.write_failing = false;
            }
            Err(err) => {
                // Everything is written again at the next poll.
                self.begun = None;
                self.written = WrittenState::default();
                if !self.write_failing {
                    self.write_failing = true;
                    // APPROVED: not lost; everything is written again at the next poll.
                    warn!(
                        code = ErrorCode::StorageGap03AuditWriteFailed.code_str(),
                        source = "contract_socket_record",
                        ?err,
                        "contract quality: which socket each instrument is on could not be \
                         saved. Tried again every few seconds; a day that stays unsaved is \
                         marked UNKNOWN"
                    );
                }
            }
        }
    }
}

/// Follows the strategy's own instruments and says so once per change.
#[derive(Default)]
struct NeedsWatch {
    /// `(day, enough, nothing missing)` last said.
    said: Option<(i64, bool, bool)>,
    quiet: BTreeSet<ContractKey>,
    polls: u32,
}

impl NeedsWatch {
    /// Judges the strategy's instruments: the check, whether enough arrive, and
    /// whether to say so (the first of the day, and each change).
    fn judge(
        &mut self,
        day: i64,
        needed: &Needed,
        live: &LiveMap,
        delivering: SocketsNow,
        min_pct: u32,
    ) -> (NeedCheck, bool, bool) {
        let check = check_needed(&needed.keys, |key| {
            live.get(&key).is_some_and(|spot| delivering.reaches(*spot))
        });
        // A contract only still held from an earlier run takes no entry: one
        // that is gone from the feed must not stop the strategy's own list.
        let enough = check.without(&needed.held_only).enough(min_pct);
        let now = (day, enough, check.missing.is_empty());
        let say = self.said != Some(now);
        self.said = Some(now);
        (check, enough, say)
    }

    /// The strategy's instruments that have just gone quiet.
    fn newly_quiet(&mut self, needed: &Needed, seen: &[QuietNow], limit: u32) -> Vec<ContractKey> {
        let quiet: BTreeSet<ContractKey> = seen
            .iter()
            .filter(|q| q.now_secs >= limit && needed.keys.binary_search(&q.key).is_ok())
            .map(|q| q.key)
            .collect();
        let new = quiet.difference(&self.quiet).copied().collect();
        self.quiet = quiet;
        new
    }

    fn run(&mut self, now_ist_ns: i64, poller: &Poller, delivering: SocketsNow) {
        let day = ist_day_of_ist_nanos(now_ist_ns);
        let secs = super::secs_of_day(now_ist_ns);
        if !needs_window_contains(secs, super::gate::session_window_for_ist_day(day)) {
            return;
        }
        let Some(needed) = needed_now() else {
            return;
        };
        let config = &poller.config;
        let min_pct = config.min_needed_live_pct;
        let (check, enough, say) = self.judge(day, &needed, &poller.live, delivering, min_pct);
        poller.gate.publish_needs(day, enough);
        if say && check.missing.is_empty() {
            info!(
                strategy = %needed.strategy,
                version = needed.version,
                needed = check.needed,
                "every instrument the strategy needs is arriving"
            );
        } else if say {
            warn!(
                strategy = %needed.strategy,
                version = needed.version,
                needed = check.needed,
                live = check.live,
                min_needed_live_pct = min_pct,
                enough,
                gate_enabled = config.gate_enabled,
                missing = %name_keys(&check.missing),
                "some instruments the strategy needs are not arriving. With the gate on, new \
                 entries stop while too few arrive; exits never wait"
            );
        }
        self.polls = self.polls.wrapping_add(1);
        if !self.polls.is_multiple_of(POLLS_PER_QUIET_LOOK) {
            return;
        }
        let Some(book) = live_quiet_book() else {
            return;
        };
        let new = self.newly_quiet(&needed, &book.read_day(day), config.needed_quiet_secs);
        if !new.is_empty() {
            warn!(
                strategy = %needed.strategy,
                quiet = new.len(),
                quiet_secs = config.needed_quiet_secs,
                names = %name_keys(&new),
                "instruments the strategy needs have sent nothing for a while; the feed's own \
                 page looks only for a whole share of the feed going quiet"
            );
        }
    }
}

/// Polls for the life of the process.
pub(super) async fn run_live_poll(config: ContractQualityConfig, gate: &'static QualityGate) {
    let mut poller = Poller::new(config, PathBuf::from(SOCKET_LOG_DIR), gate);
    let mut needs = NeedsWatch::default();
    loop {
        let now_ist_ns = crate::live_fill::wall_ist_ns();
        let delivering = SocketsNow::read(now_ist_ns);
        poller.poll(&PollInputs {
            now_ist_ns,
            now: Instant::now(),
            book: watched_book(),
            backup: crate::main_feed_backup::published_keys(),
            connected: SocketsNow::read_connected(),
            feed_health: crate::dhan_feed_stack::FEED_HEALTH.get().map(Arc::clone),
        });
        needs.run(now_ist_ns, &poller, delivering);
        tokio::time::sleep(Duration::from_secs(POLL_SECS)).await;
    }
}

#[cfg(test)]
#[path = "live_tests.rs"]
mod tests;
