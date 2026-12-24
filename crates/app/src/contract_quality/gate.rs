//! The paper-entry gate: may a NEW position be opened in this instrument now?
//!
//! OFF by default (`[contract_quality] gate_enabled = false`), and then it
//! costs one relaxed load. An exit never reaches it: the caller asks for a new
//! entry only. It places nothing and closes nothing.
//!
//! With the gate on, an entry is refused, first match wins, with a reason the
//! existing `live_order_events` Reject row keeps:
//!
//! | reason | when |
//! |---|---|
//! | `contract_not_live` | it is on no main-feed socket, or nobody has checked in the last [`LIVE_CHECK_MAX_AGE_SECS`] |
//! | `contract_hole` | its socket is not delivering and it has no backup copy on one that is |
//! | `contract_needs_not_live` | fewer of the strategy's instruments are live than the owner's minimum, or that was not judged today |
//! | `contract_quality_bad` | its last session was marked `BAD` |
//! | `contract_quality_unknown` | it has no mark, or `UNKNOWN`, and the owner's setting blocks that |
//!
//! The vendor gives an expired contract's id to a new one, so a derivative's
//! mark counts only while its stored name is still that id's name today;
//! otherwise it is unknown.
//!
//! Cost per entry: about seventy atomic loads (two per socket slot), three
//! pointer loads, three hash probes and one compare of a short name. O(1), no
//! lock, no allocation, once per order and never per tick.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};

use arc_swap::ArcSwapOption;
use tickvault_common::constants::{
    EXCHANGE_SEGMENT_BSE_EQ, EXCHANGE_SEGMENT_IDX_I, EXCHANGE_SEGMENT_NSE_EQ,
};
use tickvault_common::segment::segment_code_to_str;
use tickvault_core::websocket::pool_supervisor;
use tickvault_storage::candle_contract_labels::{CandleContractLabels, candle_contract_labels};

use super::ContractKey;
use super::grade::{Grade, SOCKET_SLOTS};

/// Oldest socket check an entry is judged on.
pub const LIVE_CHECK_MAX_AGE_SECS: i64 = 60;

/// Longest a socket may send nothing in the session and still read as
/// delivering: the feed's own fast silence limit for a main-feed socket.
pub const SOCKET_FRESH_SECS: i64 = 60;

/// Entries the gate refused, by reason (local `/metrics` only).
pub const ENTRIES_BLOCKED_COUNTER: &str = "tv_contract_quality_entries_blocked_total";

const NANOS_PER_SEC: i64 = 1_000_000_000;
const MILLIS_PER_SEC: i64 = 1_000;

/// Sockets are held to [`SOCKET_FRESH_SECS`] from 09:16 to 15:30 IST. Before
/// that the exchange itself is quiet, so any frame since the start counts.
const FRESH_FROM_SECS_OF_DAY: u32 = 33_360;
const FRESH_TO_SECS_OF_DAY: u32 = 55_800;

/// Why an entry is refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryBlock {
    NotLive,
    Hole,
    NeedsNotLive,
    QualityBad,
    QualityUnknown,
}

impl EntryBlock {
    /// Every reason, for the counter's zero registration.
    pub const ALL: [Self; 5] = [
        Self::NotLive,
        Self::Hole,
        Self::NeedsNotLive,
        Self::QualityBad,
        Self::QualityUnknown,
    ];

    /// The Reject row's reason.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotLive => "contract_not_live",
            Self::Hole => "contract_hole",
            Self::NeedsNotLive => "contract_needs_not_live",
            Self::QualityBad => "contract_quality_bad",
            Self::QualityUnknown => "contract_quality_unknown",
        }
    }
}

/// The sockets one instrument is on now.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LiveSpot {
    /// The socket it was subscribed on, `None` when its number is not known.
    pub primary: Option<u8>,
    /// The socket of its backup copy.
    pub backup: Option<u8>,
}

/// Every instrument on the main feed now.
pub type LiveMap = HashMap<ContractKey, LiveSpot, ahash::RandomState>;

/// One instrument's mark and the name it had on the marked day.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredMark {
    /// The mark.
    pub grade: Grade,
    /// The contract's name that day, empty when it was not known.
    pub contract: Box<str>,
}

/// The last session's marks, for entries on `for_day`.
#[derive(Clone, Debug, Default)]
pub struct Marks {
    /// The IST day they were loaded for.
    pub for_day: i64,
    /// Mark per instrument.
    pub by_key: HashMap<ContractKey, StoredMark, ahash::RandomState>,
}

impl Marks {
    /// The mark of `key`, [`Grade::Unknown`] when there is none, or when
    /// `names` does not show that a derivative's id is still the contract that
    /// was marked. A `BAD` one is let go only when the names are known to
    /// differ. An index or a share keeps its id. O(1).
    #[must_use]
    pub fn grade_of(&self, key: ContractKey, names: &CandleContractLabels) -> Grade {
        let Some(mark) = self.by_key.get(&key) else {
            return Grade::Unknown;
        };
        if matches!(
            key.1,
            EXCHANGE_SEGMENT_IDX_I | EXCHANGE_SEGMENT_NSE_EQ | EXCHANGE_SEGMENT_BSE_EQ
        ) {
            return mark.grade;
        }
        let now: &str = i64::try_from(key.0)
            .ok()
            .and_then(|id| names.get(&(id, segment_code_to_str(key.1))))
            .map_or("", |name| name.as_ref());
        let known = !now.is_empty() && !mark.contract.is_empty();
        let same = known && *now == *mark.contract;
        if same || (!known && mark.grade == Grade::Bad) {
            mark.grade
        } else {
            Grade::Unknown
        }
    }
}

/// One bit per main-feed socket that is delivering now.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SocketsNow(u32);

impl SocketsNow {
    /// `down` is the feed's down mask, `last_frame_ms` each socket's last
    /// frame (unix millis). Pure, O(32).
    #[must_use]
    pub fn judge(
        down: u64,
        last_frame_ms: impl Fn(u8) -> Option<i64>,
        now_ms: i64,
        secs_of_day: u32,
    ) -> Self {
        let held_to_fresh = (FRESH_FROM_SECS_OF_DAY..FRESH_TO_SECS_OF_DAY).contains(&secs_of_day);
        let mut bits = 0_u32;
        for slot in 0..SOCKET_SLOTS {
            let Ok(slot) = u8::try_from(slot) else {
                break;
            };
            let Some(last) = last_frame_ms(slot) else {
                continue;
            };
            let fresh =
                !held_to_fresh || now_ms.saturating_sub(last) <= SOCKET_FRESH_SECS * MILLIS_PER_SEC;
            if down & (1 << slot) == 0 && fresh {
                bits |= 1 << slot;
            }
        }
        Self(bits)
    }

    /// The sockets that are connected and have ever sent a frame, however
    /// long ago: what the day record calls "not down". A market halt silences
    /// every socket at once, and that is not a down-time.
    #[must_use]
    pub fn read_connected() -> Self {
        Self::judge(
            pool_supervisor::live_shed::main_feed_socket_loss_state(),
            pool_supervisor::last_frame_wall_ms,
            0,
            0,
        )
    }

    /// The real sockets at `now_ist_ns` (IST epoch nanos).
    #[must_use]
    pub fn read(now_ist_ns: i64) -> Self {
        let now_ms = now_ist_ns
            .saturating_sub(tickvault_common::constants::IST_UTC_OFFSET_NANOS)
            .div_euclid(NANOS_PER_SEC / MILLIS_PER_SEC);
        Self::judge(
            pool_supervisor::live_shed::main_feed_socket_loss_state(),
            pool_supervisor::last_frame_wall_ms,
            now_ms,
            super::secs_of_day(now_ist_ns),
        )
    }

    /// Whether socket `slot` is delivering. An unknown socket is not.
    #[must_use]
    pub fn delivering(self, slot: Option<u8>) -> bool {
        slot.is_some_and(|s| usize::from(s) < SOCKET_SLOTS && self.0 & (1 << s) != 0)
    }

    /// Whether either copy of an instrument is arriving.
    #[must_use]
    pub fn reaches(self, spot: LiveSpot) -> bool {
        self.delivering(spot.primary) || self.delivering(spot.backup)
    }
}

/// See the module header.
#[derive(Debug)]
pub struct QualityGate {
    on: AtomicBool,
    block_unknown: AtomicBool,
    live: ArcSwapOption<LiveMap>,
    live_checked_ns: AtomicI64,
    /// `(day + 1) << 1 | enough`, 0 before the first judgement.
    needs: AtomicU64,
    marks: ArcSwapOption<Marks>,
}

impl Default for QualityGate {
    fn default() -> Self {
        Self::new()
    }
}

impl QualityGate {
    /// A gate that is off and knows nothing.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            on: AtomicBool::new(false),
            block_unknown: AtomicBool::new(true),
            live: ArcSwapOption::const_empty(),
            live_checked_ns: AtomicI64::new(i64::MIN),
            needs: AtomicU64::new(0),
            marks: ArcSwapOption::const_empty(),
        }
    }

    /// The boot turns the gate on (or leaves it off) once, from the config.
    pub fn configure(&self, on: bool, block_unknown: bool) {
        self.block_unknown.store(block_unknown, Ordering::Release);
        self.on.store(on, Ordering::Release);
    }

    /// Publishes where every instrument is.
    pub fn publish_live(&self, map: Arc<LiveMap>) {
        self.live.store(Some(map));
    }

    /// Says the published map still held at `now_ist_ns`.
    pub fn note_live_checked(&self, now_ist_ns: i64) {
        self.live_checked_ns.store(now_ist_ns, Ordering::Release);
    }

    /// Publishes whether enough of the strategy's instruments are live.
    pub fn publish_needs(&self, day: i64, enough: bool) {
        self.needs.store(needs_word(day, enough), Ordering::Release);
    }

    /// Publishes the marks entries are judged by.
    pub fn publish_marks(&self, marks: Arc<Marks>) {
        self.marks.store(Some(marks));
    }

    /// Whether marks for `day` are loaded.
    #[must_use]
    pub fn has_marks_for(&self, day: i64) -> bool {
        self.marks.load().as_ref().is_some_and(|m| m.for_day == day)
    }

    /// Why a NEW entry in `key` on IST day `day` is refused now, or `None`.
    /// The caller never asks for an exit. One relaxed load while the gate is
    /// off.
    #[inline]
    #[must_use]
    pub fn entry_block(&self, key: ContractKey, day: i64) -> Option<EntryBlock> {
        if !self.on.load(Ordering::Relaxed) {
            return None;
        }
        let now_ist_ns = crate::live_fill::wall_ist_ns();
        let sockets = SocketsNow::read(now_ist_ns);
        let block = self.judge(key, day, now_ist_ns, sockets, &candle_contract_labels())?;
        metrics::counter!(ENTRIES_BLOCKED_COUNTER, "reason" => block.as_str()).increment(1);
        Some(block)
    }

    /// The decision, with the clock, the sockets and today's names passed in.
    fn judge(
        &self,
        key: ContractKey,
        day: i64,
        now_ist_ns: i64,
        sockets: SocketsNow,
        names: &CandleContractLabels,
    ) -> Option<EntryBlock> {
        let age = now_ist_ns.saturating_sub(self.live_checked_ns.load(Ordering::Acquire));
        let spot = self.live.load().as_ref().and_then(|m| m.get(&key).copied());
        let Some(spot) = spot.filter(|_| age <= LIVE_CHECK_MAX_AGE_SECS * NANOS_PER_SEC) else {
            return Some(EntryBlock::NotLive);
        };
        if !sockets.reaches(spot) {
            return Some(EntryBlock::Hole);
        }
        if self.needs.load(Ordering::Acquire) != needs_word(day, true) {
            return Some(EntryBlock::NeedsNotLive);
        }
        let marks = self.marks.load();
        let mark = marks
            .as_ref()
            .filter(|m| m.for_day == day)
            .map_or(Grade::Unknown, |m| m.grade_of(key, names));
        match mark {
            Grade::Bad => Some(EntryBlock::QualityBad),
            Grade::Unknown if self.block_unknown.load(Ordering::Acquire) => {
                Some(EntryBlock::QualityUnknown)
            }
            Grade::Ok | Grade::Usable | Grade::Unknown => None,
        }
    }
}

const fn needs_word(day: i64, enough: bool) -> u64 {
    (day.unsigned_abs().wrapping_add(1) << 1) | enough as u64
}

/// The process's gate.
pub static GATE: QualityGate = QualityGate::new();

/// The gate a chain asks: [`GATE`]. Each unit test gets its own, off, so one
/// test can never refuse another's entries.
#[cfg(not(test))]
#[must_use]
pub fn default_gate() -> &'static QualityGate {
    &GATE
}

/// Test build: a fresh gate per call (leaked, a few bytes each).
#[cfg(test)]
#[must_use]
pub fn default_gate() -> &'static QualityGate {
    Box::leak(Box::new(QualityGate::new()))
}

/// Registers the counter at 0 per reason, so "none" is a reading.
pub fn register_gate_metrics() {
    for block in EntryBlock::ALL {
        metrics::counter!(ENTRIES_BLOCKED_COUNTER, "reason" => block.as_str()).increment(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const KEY: ContractKey = (27, 2);
    const DAY: i64 = 20_811;
    const NOW: i64 = 1_000_000 * NANOS_PER_SEC;
    const NAME: &str = "NIFTY-29Dec2026-26000-CE";

    fn names(name: &str) -> CandleContractLabels {
        CandleContractLabels::from_iter([((27, "NSE_FNO"), Arc::from(name))])
    }

    /// Asks with `KEY` still named as it was when it was marked.
    fn ask(
        gate: &QualityGate,
        key: ContractKey,
        day: i64,
        now: i64,
        sockets: SocketsNow,
    ) -> Option<EntryBlock> {
        gate.judge(key, day, now, sockets, &names(NAME))
    }

    /// A gate on with everything in order for `KEY` on socket 1.
    fn ready(mark: Grade) -> QualityGate {
        let gate = QualityGate::new();
        gate.configure(true, true);
        let mut live = LiveMap::default();
        live.insert(
            KEY,
            LiveSpot {
                primary: Some(1),
                backup: None,
            },
        );
        gate.publish_live(Arc::new(live));
        gate.note_live_checked(NOW);
        gate.publish_needs(DAY, true);
        let mut marks = Marks {
            for_day: DAY,
            ..Marks::default()
        };
        marks.by_key.insert(
            KEY,
            StoredMark {
                grade: mark,
                contract: NAME.into(),
            },
        );
        gate.publish_marks(Arc::new(marks));
        gate
    }

    fn sockets(slots: &[u8]) -> SocketsNow {
        SocketsNow(slots.iter().fold(0, |bits, s| bits | (1_u32 << *s)))
    }

    #[test]
    fn test_entry_block_is_none_while_the_gate_is_off_as_default_gate_ships() {
        assert_eq!(QualityGate::new().entry_block(KEY, DAY), None);
        assert_eq!(GATE.entry_block(KEY, DAY), None, "ships off");
        assert_eq!(default_gate().entry_block(KEY, DAY), None);
    }

    #[test]
    fn test_entry_block_with_the_gate_on_and_nothing_known_refuses_and_register_gate_metrics() {
        let gate = QualityGate::new();
        gate.configure(true, false);
        assert_eq!(gate.entry_block(KEY, DAY), Some(EntryBlock::NotLive));
        register_gate_metrics();
    }

    #[test]
    fn test_judge_marks_and_the_owners_choice_for_unknown() {
        let up = sockets(&[1]);
        for (mark, strict, loose) in [
            (Grade::Ok, None, None),
            (Grade::Usable, None, None),
            (
                Grade::Bad,
                Some(EntryBlock::QualityBad),
                Some(EntryBlock::QualityBad),
            ),
            (Grade::Unknown, Some(EntryBlock::QualityUnknown), None),
        ] {
            let gate = ready(mark);
            assert_eq!(ask(&gate, KEY, DAY, NOW, up), strict);
            gate.configure(true, false);
            assert_eq!(ask(&gate, KEY, DAY, NOW, up), loose);
        }
    }

    #[test]
    fn test_publish_marks_and_has_marks_for_another_day_read_as_unknown() {
        let gate = ready(Grade::Ok);
        gate.publish_needs(DAY + 1, true);
        assert!(gate.has_marks_for(DAY) && !gate.has_marks_for(DAY + 1));
        assert_eq!(
            ask(&gate, KEY, DAY + 1, NOW, sockets(&[1])),
            Some(EntryBlock::QualityUnknown)
        );
    }

    #[test]
    fn test_grade_of_a_reused_derivative_id_is_unknown_and_a_share_keeps_its_mark() {
        let mark = |grade, name: &str| StoredMark {
            grade,
            contract: name.into(),
        };
        let mut marks = Marks::default();
        marks.by_key.insert(KEY, mark(Grade::Ok, NAME));
        marks.by_key.insert((28, 2), mark(Grade::Ok, ""));
        marks.by_key.insert((27, 1), mark(Grade::Bad, "TCS"));
        assert_eq!(marks.grade_of(KEY, &names(NAME)), Grade::Ok);
        let reused = names("NIFTY-05Jan2027-26000-CE");
        assert_eq!(marks.grade_of(KEY, &reused), Grade::Unknown);
        let none = CandleContractLabels::default();
        assert_eq!(marks.grade_of(KEY, &none), Grade::Unknown);
        assert_eq!(marks.grade_of((28, 2), &none), Grade::Unknown);
        marks.by_key.insert((28, 2), mark(Grade::Bad, ""));
        assert_eq!(marks.grade_of((28, 2), &none), Grade::Bad, "not let go");
        assert_eq!(marks.grade_of((27, 1), &none), Grade::Bad);
        assert_eq!(marks.grade_of((29, 1), &none), Grade::Unknown);
        let gate = ready(Grade::Bad);
        assert_eq!(
            gate.judge(KEY, DAY, NOW, sockets(&[1]), &reused),
            Some(EntryBlock::QualityUnknown),
            "another contract's mark is never used"
        );
    }

    #[test]
    fn test_publish_live_a_dead_socket_is_a_hole_unless_the_backup_delivers() {
        let gate = ready(Grade::Ok);
        assert_eq!(
            ask(&gate, KEY, DAY, NOW, sockets(&[0, 2])),
            Some(EntryBlock::Hole)
        );
        let mut live = LiveMap::default();
        live.insert(
            KEY,
            LiveSpot {
                primary: Some(1),
                backup: Some(0),
            },
        );
        gate.publish_live(Arc::new(live));
        assert_eq!(ask(&gate, KEY, DAY, NOW, sockets(&[0])), None);
        // The same id in another segment is another instrument.
        assert_eq!(
            ask(&gate, (27, 0), DAY, NOW, sockets(&[0])),
            Some(EntryBlock::NotLive)
        );
    }

    #[test]
    fn test_note_live_checked_an_old_check_is_not_trusted() {
        let gate = ready(Grade::Ok);
        let limit = LIVE_CHECK_MAX_AGE_SECS * NANOS_PER_SEC;
        assert_eq!(ask(&gate, KEY, DAY, NOW + limit, sockets(&[1])), None);
        assert_eq!(
            ask(&gate, KEY, DAY, NOW + limit + 1, sockets(&[1])),
            Some(EntryBlock::NotLive)
        );
    }

    #[test]
    fn test_publish_needs_below_the_minimum_or_from_another_day_refuses() {
        let gate = ready(Grade::Ok);
        for (day, enough) in [(DAY, false), (DAY - 1, true)] {
            gate.publish_needs(day, enough);
            assert_eq!(
                ask(&gate, KEY, DAY, NOW, sockets(&[1])),
                Some(EntryBlock::NeedsNotLive)
            );
        }
    }

    #[test]
    fn test_sockets_now_judge_delivering_reaches_and_read_connected() {
        let last = |slot: u8| match slot {
            0 => Some(1_000_000),
            1 => Some(1_000_000 - 60_001),
            2 => Some(1_000_000),
            _ => None,
        };
        // In session: 1 is stale, 2 is down, 3 never sent anything.
        let s = SocketsNow::judge(1 << 2, last, 1_000_000, 40_000);
        assert_eq!(s, sockets(&[0]));
        // Before 09:16 a quiet socket that ever sent something is fine.
        let early = SocketsNow::judge(1 << 2, last, 1_000_000, 33_359);
        assert_eq!(early, sockets(&[0, 1]));
        assert!(!s.delivering(None) && !s.delivering(Some(32)) && !s.delivering(Some(255)));
        assert!(s.reaches(LiveSpot {
            primary: None,
            backup: Some(0)
        }));
        // A socket that sends nothing is still connected, never the reverse.
        let connected = SocketsNow::judge(1 << 2, last, 0, 0);
        assert_eq!(connected, sockets(&[0, 1]));
        // Socket 31 is never dialled, so both readers of the real ones agree.
        assert!(!SocketsNow::read(NOW).delivering(Some(31)));
        assert!(!SocketsNow::read_connected().delivering(Some(31)));
    }

    #[test]
    fn test_entry_block_as_str_is_distinct() {
        let names: std::collections::HashSet<_> =
            EntryBlock::ALL.iter().map(|b| b.as_str()).collect();
        assert_eq!(names.len(), EntryBlock::ALL.len());
    }

    proptest! {
        /// An entry passes only when every single condition holds.
        #[test]
        fn proptest_judge_passes_only_when_everything_is_known_and_good(
            on_map in any::<bool>(), age_secs in 0_i64..200, up in any::<bool>(),
            enough in any::<bool>(), day_ok in any::<bool>(), mark in 0_usize..4,
            strict in any::<bool>(),
        ) {
            let mark = [Grade::Ok, Grade::Usable, Grade::Bad, Grade::Unknown][mark];
            let gate = ready(mark);
            gate.configure(true, strict);
            if !on_map {
                gate.publish_live(Arc::new(LiveMap::default()));
            }
            gate.publish_needs(DAY, enough);
            let day = if day_ok { DAY } else { DAY + 1 };
            let now = NOW + age_secs * NANOS_PER_SEC;
            let got = ask(&gate, KEY, day, now, if up { sockets(&[1]) } else { sockets(&[]) });
            let good = on_map && age_secs <= LIVE_CHECK_MAX_AGE_SECS && up && enough && day_ok
                && match mark {
                    Grade::Ok | Grade::Usable => true,
                    Grade::Bad => false,
                    Grade::Unknown => !strict,
                };
            prop_assert_eq!(got.is_none(), good);
        }
    }
}
