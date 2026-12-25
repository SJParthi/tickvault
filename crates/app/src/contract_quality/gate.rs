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
use chrono::NaiveDate;
use tickvault_common::constants::{
    EXCHANGE_SEGMENT_BSE_EQ, EXCHANGE_SEGMENT_IDX_I, EXCHANGE_SEGMENT_NSE_EQ,
    TICK_PERSIST_END_SECS_OF_DAY_IST,
};
use tickvault_common::segment::segment_code_to_str;
use tickvault_core::websocket::pool_supervisor;
use tickvault_storage::candle_contract_labels::{CandleContractLabels, candle_contract_labels};

use super::ContractKey;
use super::grade::{Grade, SOCKET_SLOTS};
use crate::trade_safety::ist_day_of_ist_nanos;

/// Oldest socket check an entry is judged on.
pub const LIVE_CHECK_MAX_AGE_SECS: i64 = 60;

/// Longest a socket may send nothing in the session and still read as
/// delivering: the feed's own fast silence limit for a main-feed socket.
pub const SOCKET_FRESH_SECS: i64 = 60;

/// Entries the gate refused, by reason (local `/metrics` only).
pub const ENTRIES_BLOCKED_COUNTER: &str = "tv_contract_quality_entries_blocked_total";

const NANOS_PER_SEC: i64 = 1_000_000_000;
const MILLIS_PER_SEC: i64 = 1_000;

/// Regular session open (09:15 IST) and close (15:45 IST, matching
/// [`TICK_PERSIST_END_SECS_OF_DAY_IST`]) used when the calendar has no
/// replacement own session for the day.
pub(super) const REGULAR_SESSION_OPEN_SECS: u32 = 33_300;
pub(super) const REGULAR_SESSION_CLOSE_SECS: u32 = TICK_PERSIST_END_SECS_OF_DAY_IST;
const FRESH_WARMUP_SECS: u32 = 60;
const MAX_SECS_OF_DAY: u32 = 86_400;
/// 11 bits hold any minute of day `0..=1_440` (`2^11 = 2_048`); 4 fields take
/// 44 bits, leaving 20 bits for `ist_day + 1` (~2,870 years from epoch).
const MIN_BITS: u32 = 11;
const MIN_MASK: u64 = (1_u64 << MIN_BITS) - 1;
const DAY_SHIFT: u32 = 4 * MIN_BITS;
const MAX_DAY_KEY: u64 = 1_u64 << (64 - DAY_SHIFT);

const _: () = assert!(MAX_SECS_OF_DAY / 60 <= MIN_MASK as u32);
const _: () = assert!(REGULAR_SESSION_OPEN_SECS.is_multiple_of(60));
const _: () = assert!(REGULAR_SESSION_CLOSE_SECS.is_multiple_of(60));

/// Active session window(s) for one IST day:
/// - `primary`: either the day's own replacement session (e.g. a holiday
///   Muhurat or special afternoon-only Sunday session) or the regular
///   `09:15..15:45 IST` window.
/// - `extra`: an optional second window on the same regular trading day (e.g.
///   an evening Muhurat session on a regular weekday), so neither session
///   blinds the other.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct DaySessionWindows {
    pub(super) primary: (u32, u32),
    pub(super) extra: Option<(u32, u32)>,
}

impl DaySessionWindows {
    pub(super) const REGULAR: Self = Self {
        primary: (REGULAR_SESSION_OPEN_SECS, REGULAR_SESSION_CLOSE_SECS),
        extra: None,
    };

    pub(super) const fn single(window: (u32, u32)) -> Self {
        Self {
            primary: window,
            extra: None,
        }
    }

    /// Whether `secs_of_day` is past the 60 s opening warmup and before the
    /// close of any session window on this day. O(1).
    pub(super) const fn holds_freshness(self, secs_of_day: u32) -> bool {
        const fn in_one(window: (u32, u32), secs_of_day: u32) -> bool {
            let fresh_from = window.0.saturating_add(FRESH_WARMUP_SECS);
            secs_of_day >= fresh_from && secs_of_day < window.1
        }
        in_one(self.primary, secs_of_day)
            || match self.extra {
                Some(extra) => in_one(extra, secs_of_day),
                None => false,
            }
    }

    /// Whether `secs_of_day` falls within `[open - preopen_secs, close)` of
    /// any session window on this day. O(1).
    pub(super) const fn contains_with_preopen(self, secs_of_day: u32, preopen_secs: u32) -> bool {
        const fn in_one(window: (u32, u32), secs_of_day: u32, preopen_secs: u32) -> bool {
            let from = window.0.saturating_sub(preopen_secs);
            secs_of_day >= from && secs_of_day < window.1
        }
        in_one(self.primary, secs_of_day, preopen_secs)
            || match self.extra {
                Some(extra) => in_one(extra, secs_of_day, preopen_secs),
                None => false,
            }
    }
}

/// Resolves a day's session window(s) from its optional replacement session
/// (`own_session_on_ist_day`) and optional Muhurat session
/// (`installed_muhurat_session_secs`). Pure, O(1).
pub(super) fn resolve_day_windows(
    own_session: Option<(u32, u32)>,
    muhurat_session: Option<(u32, u32)>,
) -> DaySessionWindows {
    let valid = |&(s, e): &(u32, u32)| s < e && e <= MAX_SECS_OF_DAY;
    if let Some(own) = own_session.filter(valid) {
        return DaySessionWindows::single(own);
    }
    DaySessionWindows {
        primary: (REGULAR_SESSION_OPEN_SECS, REGULAR_SESSION_CLOSE_SECS),
        extra: muhurat_session.filter(valid),
    }
}

const fn pack_day_windows(day_key: u64, windows: DaySessionWindows) -> Option<u64> {
    if day_key == 0 || day_key >= MAX_DAY_KEY {
        return None;
    }
    let (p_open, p_close) = windows.primary;
    if p_open >= p_close || p_close > MAX_SECS_OF_DAY || p_open % 60 != 0 || p_close % 60 != 0 {
        return None;
    }
    let (e_open_m, e_close_m) = match windows.extra {
        Some((e_open, e_close)) => {
            if e_open >= e_close
                || e_close > MAX_SECS_OF_DAY
                || e_open % 60 != 0
                || e_close % 60 != 0
            {
                return None;
            }
            ((e_open / 60) as u64, (e_close / 60) as u64)
        }
        None => (0, 0),
    };
    let p_open_m = (p_open / 60) as u64;
    let p_close_m = (p_close / 60) as u64;
    Some(
        (day_key << DAY_SHIFT)
            | (p_open_m << (3 * MIN_BITS))
            | (p_close_m << (2 * MIN_BITS))
            | (e_open_m << MIN_BITS)
            | e_close_m,
    )
}

const fn unpack_day_windows(packed: u64, day_key: u64) -> Option<DaySessionWindows> {
    if packed == 0 || (packed >> DAY_SHIFT) != day_key {
        return None;
    }
    // APPROVED: each field is 11 bits (<= 1_440) and multiplied by 60 (<= 86_400 < u32::MAX).
    #[allow(clippy::cast_possible_truncation)]
    let p_open = (((packed >> (3 * MIN_BITS)) & MIN_MASK) as u32) * 60;
    // APPROVED: each field is 11 bits (<= 1_440) and multiplied by 60 (<= 86_400 < u32::MAX).
    #[allow(clippy::cast_possible_truncation)]
    let p_close = (((packed >> (2 * MIN_BITS)) & MIN_MASK) as u32) * 60;
    // APPROVED: each field is 11 bits (<= 1_440) and multiplied by 60 (<= 86_400 < u32::MAX).
    #[allow(clippy::cast_possible_truncation)]
    let e_open = (((packed >> MIN_BITS) & MIN_MASK) as u32) * 60;
    // APPROVED: each field is 11 bits (<= 1_440) and multiplied by 60 (<= 86_400 < u32::MAX).
    #[allow(clippy::cast_possible_truncation)]
    let e_close = ((packed & MIN_MASK) as u32) * 60;
    let extra = if e_close == 0 {
        None
    } else {
        Some((e_open, e_close))
    };
    Some(DaySessionWindows {
        primary: (p_open, p_close),
        extra,
    })
}

/// 1-slot lock-free per-day cache packing
/// `(ist_day + 1) << 44 | p_open_m << 33 | p_close_m << 22 | e_open_m << 11 | e_close_m`.
/// Refuses to cache when `lookup` returns `None` (no calendar installed yet),
/// preventing boot-order cache poisoning.
struct DaySessionCache(AtomicU64);

impl DaySessionCache {
    const fn new() -> Self {
        Self(AtomicU64::new(0))
    }

    fn windows_for(
        &self,
        ist_day: i64,
        lookup: impl FnOnce(u32, NaiveDate) -> Option<DaySessionWindows>,
    ) -> DaySessionWindows {
        let Some(date) = tickvault_storage::ltt_correction::ist_day_date(ist_day) else {
            return DaySessionWindows::REGULAR;
        };
        let Ok(day_u32) = u32::try_from(ist_day) else {
            return DaySessionWindows::REGULAR;
        };
        let day_key = u64::from(day_u32) + 1;
        let packed = self.0.load(Ordering::Relaxed);
        if let Some(windows) = unpack_day_windows(packed, day_key) {
            return windows;
        }
        let Some(windows) = lookup(day_u32, date) else {
            // Calendar is not installed yet: return regular hours WITHOUT
            // writing to the cache so early boot queries cannot poison it.
            return DaySessionWindows::REGULAR;
        };
        if let Some(word) = pack_day_windows(day_key, windows) {
            self.0.store(word, Ordering::Relaxed);
        }
        windows
    }
}

static SESSION_WINDOW_CACHE: DaySessionCache = DaySessionCache::new();

/// Resolves today's session window(s) in O(1) via a 1-slot per-day atomic
/// cache:
/// - Replacement special/holiday Muhurat session when `own_session_on_ist_day`
///   is present;
/// - Regular `09:15..15:45 IST` plus any evening/extra Muhurat session when
///   `own_session_on_ist_day` is absent;
/// - Does NOT cache before the trading calendar is installed.
pub(super) fn session_window_for_ist_day(ist_day: i64) -> DaySessionWindows {
    SESSION_WINDOW_CACHE.windows_for(ist_day, |day_u32, date| {
        tickvault_common::market_hours::installed_calendar_session_day(date)?;
        let own = tickvault_common::market_hours::own_session_on_ist_day(day_u32);
        let muhurat = if own.is_some() {
            None
        } else {
            tickvault_common::market_hours::installed_muhurat_session_secs(date)
        };
        Some(resolve_day_windows(own, muhurat))
    })
}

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
    /// frame (unix millis), using the regular session window (`09:15..15:45`).
    /// Pure, O(32).
    #[must_use]
    pub fn judge(
        down: u64,
        last_frame_ms: impl Fn(u8) -> Option<i64>,
        now_ms: i64,
        secs_of_day: u32,
    ) -> Self {
        Self::judge_in_window(
            down,
            last_frame_ms,
            now_ms,
            secs_of_day,
            DaySessionWindows::REGULAR,
        )
    }

    /// [`Self::judge`] parameterized by the day's [`DaySessionWindows`] so
    /// Muhurat evening sessions, regular-day+evening Muhurat days, and regular
    /// 15:30–15:45 F&O trading enforce socket freshness identically. Pure, O(32).
    #[must_use]
    pub(super) fn judge_in_window(
        down: u64,
        last_frame_ms: impl Fn(u8) -> Option<i64>,
        now_ms: i64,
        secs_of_day: u32,
        session_windows: DaySessionWindows,
    ) -> Self {
        let held_to_fresh = session_windows.holds_freshness(secs_of_day);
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
        let window = session_window_for_ist_day(ist_day_of_ist_nanos(now_ist_ns));
        Self::judge_in_window(
            pool_supervisor::live_shed::main_feed_socket_loss_state(),
            pool_supervisor::last_frame_wall_ms,
            now_ms,
            super::secs_of_day(now_ist_ns),
            window,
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

/// Registers the counter at 0 per reason and the per-grade instrument gauges
/// at 0, so "none" is a reading from boot.
pub fn register_gate_metrics() {
    for block in EntryBlock::ALL {
        metrics::counter!(ENTRIES_BLOCKED_COUNTER, "reason" => block.as_str()).increment(0);
    }
    super::evening::register_grade_gauges();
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

    #[test]
    fn test_wave42_contract_quality_muhurat_session_cache() {
        use std::sync::atomic::AtomicUsize;

        let cache = DaySessionCache::new();
        let calls = AtomicUsize::new(0);
        let muhurat_day = 20_765_i64; // 2026-11-08 (Diwali Muhurat)
        let regular_day = muhurat_day + 1;
        let muhurat_window = DaySessionWindows::single((65_700_u32, 69_300_u32)); // 18:15..19:15 IST
        let lookup = |_day: u32, d: NaiveDate| {
            calls.fetch_add(1, Ordering::Relaxed);
            if d == tickvault_storage::ltt_correction::ist_day_date(muhurat_day).expect("date") {
                Some(muhurat_window)
            } else {
                Some(DaySessionWindows::REGULAR)
            }
        };

        // First call on Muhurat day populates cache; second call hits cache without lookup.
        assert_eq!(cache.windows_for(muhurat_day, lookup), muhurat_window);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(cache.windows_for(muhurat_day, lookup), muhurat_window);
        assert_eq!(
            calls.load(Ordering::Relaxed),
            1,
            "same day must hit 1-slot atomic cache"
        );

        // Next day invalidates the 1-slot cache and falls back to 09:15..15:45 (33_300..56_700).
        let regular = DaySessionWindows::REGULAR;
        assert_eq!(regular.primary, (33_300, TICK_PERSIST_END_SECS_OF_DAY_IST));
        assert_eq!(cache.windows_for(regular_day, lookup), regular);
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        assert_eq!(cache.windows_for(regular_day, lookup), regular);
        assert_eq!(calls.load(Ordering::Relaxed), 2);

        // Negative test day bypasses cache safely and still resolves fallback.
        assert_eq!(cache.windows_for(-1, lookup), regular);

        // Freshness checks in SocketsNow::judge_in_window:
        let last = |slot: u8| match slot {
            0 => Some(1_000_000),
            1 => Some(1_000_000 - 60_001), // stale
            _ => None,
        };
        // Regular day 15:35 IST (56_100): between 15:30 and 15:45 F&O end -> stale socket 1 rejected!
        assert_eq!(
            SocketsNow::judge_in_window(0, last, 1_000_000, 56_100, regular),
            sockets(&[0])
        );
        // After 15:45 IST (56_700): outside regular session -> freshness relaxed.
        assert_eq!(
            SocketsNow::judge_in_window(0, last, 1_000_000, 56_700, regular),
            sockets(&[0, 1])
        );
        // Muhurat evening: 18:15:59 (warmup) relaxed, 18:16:00..19:14:59 enforces freshness, 19:15 relaxed.
        assert_eq!(
            SocketsNow::judge_in_window(0, last, 1_000_000, 65_759, muhurat_window),
            sockets(&[0, 1])
        );
        assert_eq!(
            SocketsNow::judge_in_window(0, last, 1_000_000, 65_760, muhurat_window),
            sockets(&[0])
        );
        assert_eq!(
            SocketsNow::judge_in_window(0, last, 1_000_000, 69_299, muhurat_window),
            sockets(&[0])
        );
        assert_eq!(
            SocketsNow::judge_in_window(0, last, 1_000_000, 69_300, muhurat_window),
            sockets(&[0, 1])
        );

        // NeedsWatch window covers [open - 5min, close) for both regular (09:10..15:45) and Muhurat (18:10..19:15).
        assert!(!super::super::live::needs_window_contains(32_999, regular));
        assert!(super::super::live::needs_window_contains(33_000, regular));
        assert!(super::super::live::needs_window_contains(56_699, regular));
        assert!(!super::super::live::needs_window_contains(56_700, regular));
        assert!(!super::super::live::needs_window_contains(
            65_399,
            muhurat_window
        ));
        assert!(super::super::live::needs_window_contains(
            65_400,
            muhurat_window
        ));
        assert!(super::super::live::needs_window_contains(
            69_299,
            muhurat_window
        ));
        assert!(!super::super::live::needs_window_contains(
            69_300,
            muhurat_window
        ));

        // Pre-registration of both gate counters and evening grade gauges succeeds at boot.
        register_gate_metrics();
        super::super::evening::register_unsaved_rows();
    }

    #[test]
    fn test_wave42_uninstalled_calendar_does_not_poison_session_cache() {
        use std::sync::atomic::AtomicUsize;

        let cache = DaySessionCache::new();
        let installed = AtomicBool::new(false);
        let calls = AtomicUsize::new(0);
        let day = 20_765_i64;
        let muhurat_only = DaySessionWindows::single((65_700, 69_300)); // 18:15..19:15 IST

        let lookup = |_d: u32, _date: NaiveDate| {
            calls.fetch_add(1, Ordering::Relaxed);
            installed.load(Ordering::Relaxed).then_some(muhurat_only)
        };

        // Calls before the trading calendar is installed return regular hours WITHOUT
        // populating the cache, so subsequent calls keep retrying until install.
        assert_eq!(cache.windows_for(day, lookup), DaySessionWindows::REGULAR);
        assert_eq!(cache.0.load(Ordering::Relaxed), 0);
        assert_eq!(cache.windows_for(day, lookup), DaySessionWindows::REGULAR);
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        assert_eq!(cache.0.load(Ordering::Relaxed), 0);

        // Once the calendar is installed, the next call loads and caches the real window.
        installed.store(true, Ordering::Relaxed);
        assert_eq!(cache.windows_for(day, lookup), muhurat_only);
        assert_eq!(calls.load(Ordering::Relaxed), 3);
        assert_ne!(cache.0.load(Ordering::Relaxed), 0);

        // Following calls hit the 1-slot atomic cache with zero lookup calls.
        assert_eq!(cache.windows_for(day, lookup), muhurat_only);
        assert_eq!(calls.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn test_wave42_regular_trading_day_plus_evening_muhurat_keeps_both_windows_active() {
        use std::sync::atomic::AtomicUsize;

        let cache = DaySessionCache::new();
        let calls = AtomicUsize::new(0);
        let day = 20_766_i64;
        let evening_muhurat = (64_800_u32, 69_300_u32); // 18:00..19:15 IST

        // Regular trading day with an evening Muhurat session:
        // `own_session_on_ist_day` is `None`, `installed_muhurat_session_secs` is `Some(18:00..19:15)`.
        let dual = resolve_day_windows(None, Some(evening_muhurat));
        assert_eq!(
            dual,
            DaySessionWindows {
                primary: (REGULAR_SESSION_OPEN_SECS, REGULAR_SESSION_CLOSE_SECS),
                extra: Some(evening_muhurat),
            }
        );

        // Round-trip through the single-AtomicU64 DaySessionCache (O(1), lock-free).
        let lookup = |_d: u32, _date: NaiveDate| {
            calls.fetch_add(1, Ordering::Relaxed);
            Some(dual)
        };
        assert_eq!(cache.windows_for(day, lookup), dual);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(cache.windows_for(day, lookup), dual);
        assert_eq!(
            calls.load(Ordering::Relaxed),
            1,
            "dual regular+Muhurat windows must pack into single AtomicU64 cache"
        );

        let last = |slot: u8| match slot {
            0 => Some(1_000_000),
            1 => Some(1_000_000 - 60_001), // stale
            _ => None,
        };
        // 10:00 IST (36_000): active during regular session -> stale socket 1 rejected!
        assert_eq!(
            SocketsNow::judge_in_window(0, last, 1_000_000, 36_000, dual),
            sockets(&[0])
        );
        assert!(super::super::live::needs_window_contains(36_000, dual));

        // 16:30 IST (59_400): gap between 15:45 regular close and 18:00 Muhurat open -> OFF!
        assert_eq!(
            SocketsNow::judge_in_window(0, last, 1_000_000, 59_400, dual),
            sockets(&[0, 1])
        );
        assert!(!super::super::live::needs_window_contains(59_400, dual));

        // 18:30 IST (66_600): active during evening Muhurat -> stale socket 1 rejected!
        assert_eq!(
            SocketsNow::judge_in_window(0, last, 1_000_000, 66_600, dual),
            sockets(&[0])
        );
        assert!(super::super::live::needs_window_contains(66_600, dual));

        // Holiday / own replacement session (e.g. Diwali Sunday 18:15..19:15): replaces 09:15..15:45.
        let own_only = resolve_day_windows(Some((65_700, 69_300)), Some((65_700, 69_300)));
        assert_eq!(own_only, DaySessionWindows::single((65_700, 69_300)));
        assert_eq!(
            SocketsNow::judge_in_window(0, last, 1_000_000, 36_000, own_only),
            sockets(&[0, 1]),
            "replacement session must NOT enforce regular morning hours"
        );
        assert_eq!(
            SocketsNow::judge_in_window(0, last, 1_000_000, 66_600, own_only),
            sockets(&[0])
        );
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
