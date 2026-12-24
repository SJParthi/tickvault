//! One instrument's mark for one session day. Pure.
//!
//! # The mark
//!
//! | mark | meaning |
//! |---|---|
//! | `BAD` | at least one whole open-market minute is proved lost |
//! | `UNKNOWN` | it cannot be judged: an input is missing, or it traded in fewer than half of its minutes |
//! | `OK` | on a socket from the open, never blind, a candle in every minute |
//! | `USABLE` | everything between |
//!
//! `BAD` at one lost minute is brutex's own day rule (its index sweep takes a
//! day with a missing minute out of the sample). A loss is proved only two
//! ways: this app was not receiving the instrument (its socket was down, the
//! app was down, or it was on no socket) and no backup copy was; or the
//! instrument went silent between two minutes in which it was busy.
//!
//! # Busy, and why a thin contract is never `BAD` for being quiet
//!
//! Brutex calls a second-by-second silence a hole only when at least half of
//! the gaps between traded seconds are one second. This is the same half rule
//! at the grain of the stored 1-minute candles: a minute is busy with at least
//! [`BUSY_TICKS_PER_MINUTE`] ticks, and an empty stretch is a hole only when the
//! minutes on BOTH sides of it are busy, in an instrument that traded in at
//! least half of its minutes. It therefore finds a whole empty
//! minute, not a 30-second silence as brutex's does, and it is not the shared
//! brutex function. An empty minute at the start or end of the day, or beside
//! a quiet minute, is counted as not judged.
//!
//! # Which minutes count
//!
//! An app that was not running at the open lost those minutes for every
//! instrument it later subscribed, so they count as lost too.
//!
//! Only minutes the market was open: at least one index printed a candle in it,
//! or a socket or the app was down in it (then the index proves nothing). So a
//! market halt, a half day and a Muhurat evening shorten the day for every
//! instrument instead of marking them all down, with no fixed minute count.
//! And, but for that first case, only minutes after the instrument was first on
//! a socket.

use super::spans::{Span, covered_secs, intersect, subtract, tidy};

/// Ticks that make a stored minute busy: half of its sixty seconds.
pub const BUSY_TICKS_PER_MINUTE: i64 = 30;

/// Minutes one session may have (a regular one has 375).
pub const MAX_SESSION_MINUTES: usize = 448;

/// Slots of the socket register the down-times are kept by.
pub const SOCKET_SLOTS: usize = 32;

const MINUTE_SECS: u32 = 60;

/// Why a mark is what it is. Stored as `reason_bits`.
pub mod reason {
    /// No record of it ever being put on a socket that day.
    pub const NO_SUBSCRIBE_RECORD: u32 = 1;
    /// First put on a socket after the session opened.
    pub const LATE_SUBSCRIBED: u32 = 2;
    /// Blind while its socket was down.
    pub const SOCKET_GAP: u32 = 4;
    /// Blind while the app itself was down.
    pub const PROCESS_DOWN: u32 = 8;
    /// Blind because it was on no socket.
    pub const NOT_SUBSCRIBED: u32 = 16;
    /// Silent between two busy minutes.
    pub const SILENCE: u32 = 32;
    /// Traded in fewer than half of its minutes.
    pub const THIN: u32 = 64;
    /// Has empty minutes nothing can judge.
    pub const EMPTY_NOT_JUDGED: u32 = 128;
    /// No candle all day.
    pub const NEVER_TRADED: u32 = 256;
    /// On a socket whose number is not known, so its down-times are not.
    pub const SOCKET_UNKNOWN: u32 = 512;
    /// A read failed, or the day's candles were not all saved yet.
    pub const INPUTS_INCOMPLETE: u32 = 1_024;
    /// No index candle all day, so the open minutes are not known.
    pub const MARKET_UNKNOWN: u32 = 2_048;
}

/// The mark.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Grade {
    Ok,
    Usable,
    Bad,
    Unknown,
}

impl Grade {
    /// The stored `grade` text.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "OK",
            Self::Usable => "USABLE",
            Self::Bad => "BAD",
            Self::Unknown => "UNKNOWN",
        }
    }

    /// The mark of a stored text; any other text reads as [`Self::Unknown`].
    #[must_use]
    pub fn from_stored(text: &str) -> Self {
        match text {
            "OK" => Self::Ok,
            "USABLE" => Self::Usable,
            "BAD" => Self::Bad,
            _ => Self::Unknown,
        }
    }
}

/// The judged session: its first second and its whole minutes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Session {
    open: u32,
    minutes: usize,
}

impl Session {
    /// `None` for a session with no whole minute or more than
    /// [`MAX_SESSION_MINUTES`].
    #[must_use]
    pub fn new(open: u32, close: u32) -> Option<Self> {
        let minutes = usize::try_from(close.checked_sub(open)? / MINUTE_SECS).ok()?;
        (1..=MAX_SESSION_MINUTES)
            .contains(&minutes)
            .then_some(Self { open, minutes })
    }

    /// First second.
    #[must_use]
    pub const fn open(self) -> u32 {
        self.open
    }

    /// Whole minutes.
    #[must_use]
    pub const fn minutes(self) -> usize {
        self.minutes
    }

    /// The second after the last minute.
    #[must_use]
    pub fn close(self) -> u32 {
        self.minute_span(self.minutes).0
    }

    /// The minute holding IST second `secs`, when the session has it.
    #[must_use]
    pub fn minute_of(self, secs: i64) -> Option<usize> {
        let since_open = secs.checked_sub(i64::from(self.open))?;
        let minute = usize::try_from(since_open.div_euclid(i64::from(MINUTE_SECS))).ok()?;
        (minute < self.minutes).then_some(minute)
    }

    /// The seconds of minute `minute`.
    #[must_use]
    pub fn minute_span(self, minute: usize) -> Span {
        let from = self.open.saturating_add(
            u32::try_from(minute)
                .unwrap_or(u32::MAX)
                .saturating_mul(MINUTE_SECS),
        );
        (from, from.saturating_add(MINUTE_SECS))
    }
}

/// One bit per session minute.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MinuteSet([u64; MAX_SESSION_MINUTES / 64]);

impl MinuteSet {
    /// Adds a minute; one past the end is ignored.
    pub fn insert(&mut self, minute: usize) {
        if let Some(word) = self.0.get_mut(minute / 64) {
            *word |= 1_u64 << (minute % 64);
        }
    }

    /// Whether the minute is in the set.
    #[must_use]
    pub fn contains(&self, minute: usize) -> bool {
        self.0
            .get(minute / 64)
            .is_some_and(|word| word & (1_u64 << (minute % 64)) != 0)
    }

    /// Minutes in the set.
    #[must_use]
    pub fn count(&self) -> u32 {
        self.0.iter().map(|word| word.count_ones()).sum()
    }
}

/// What one instrument's stored 1-minute candles say.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CandleDay {
    /// Minutes with a candle that holds at least one tick.
    pub traded: MinuteSet,
    /// Minutes with at least [`BUSY_TICKS_PER_MINUTE`] ticks.
    pub busy: MinuteSet,
    /// Ticks.
    pub ticks: i64,
    /// Shares; the stored sign is the bar's direction, so the magnitude.
    pub volume: i64,
}

impl CandleDay {
    /// Adds one stored candle.
    pub fn add(&mut self, minute: usize, volume: i64, ticks: i64) {
        if ticks <= 0 {
            return;
        }
        self.traded.insert(minute);
        if ticks >= BUSY_TICKS_PER_MINUTE {
            self.busy.insert(minute);
        }
        self.ticks = self.ticks.saturating_add(ticks);
        self.volume = self.volume.saturating_add(volume.saturating_abs());
    }
}

/// One stretch an instrument sat on one socket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SocketStay {
    /// IST seconds, `to` exclusive.
    pub span: Span,
    /// The socket's pool-wide number, `None` when it is not known.
    pub slot: Option<u8>,
}

/// Where one instrument sat that day: its own copy, and a second copy on
/// another socket when it had one.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ContractStays {
    /// The copy the app subscribed it by.
    pub primary: Vec<SocketStay>,
    /// The backup copy.
    pub backup: Vec<SocketStay>,
}

/// The day's down-times.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DownTimes {
    slots: Vec<Vec<Span>>,
    process: Vec<Span>,
}

impl DownTimes {
    /// `gaps` are `(slot, span)`; a `None` slot is the whole app.
    #[must_use]
    pub fn new(gaps: &[(Option<u8>, Span)]) -> Self {
        let of = |slot: Option<u8>| {
            tidy(
                gaps.iter()
                    .filter(|(s, _)| *s == slot)
                    .map(|(_, span)| *span)
                    .collect(),
            )
        };
        Self {
            slots: (0..SOCKET_SLOTS)
                .map(|s| of(u8::try_from(s).ok()))
                .collect(),
            process: of(None),
        }
    }

    fn slot(&self, slot: u8) -> &[Span] {
        self.slots.get(usize::from(slot)).map_or(&[], Vec::as_slice)
    }

    /// Whether any socket, or the app, was down in `span`.
    fn any_in(&self, span: Span) -> bool {
        let hits = |list: &[Span]| list.iter().any(|g| g.0 < span.1 && g.1 > span.0);
        hits(&self.process) || self.slots.iter().any(|s| hits(s))
    }
}

/// The open-market minutes of the day (module header), or `None` when no index
/// printed one candle all day. O(minutes × gaps), once a day.
#[must_use]
pub fn open_market_minutes(
    session: Session,
    index_minutes: &MinuteSet,
    down: &DownTimes,
) -> Option<MinuteSet> {
    if index_minutes.count() == 0 {
        return None;
    }
    let mut open = MinuteSet::default();
    for minute in 0..session.minutes() {
        if index_minutes.contains(minute) || down.any_in(session.minute_span(minute)) {
            open.insert(minute);
        }
    }
    Some(open)
}

/// Why an instrument was blind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HoleSource {
    SocketGap,
    ProcessDown,
    NotSubscribed,
    Silence,
}

impl HoleSource {
    /// The stored `source` text.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SocketGap => "socket_gap",
            Self::ProcessDown => "process_down",
            Self::NotSubscribed => "not_subscribed",
            Self::Silence => "silence",
        }
    }

    /// Whether this app could not have received a price in it.
    #[must_use]
    pub const fn live_blind(self) -> bool {
        !matches!(self, Self::Silence)
    }

    const fn reason(self) -> u32 {
        match self {
            Self::SocketGap => reason::SOCKET_GAP,
            Self::ProcessDown => reason::PROCESS_DOWN,
            Self::NotSubscribed => reason::NOT_SUBSCRIBED,
            Self::Silence => reason::SILENCE,
        }
    }
}

/// One blind stretch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hole {
    /// IST seconds, `to` exclusive.
    pub span: Span,
    /// Why.
    pub source: HoleSource,
    /// The socket that was down.
    pub slot: Option<u8>,
    /// Whole minutes inside it that have a candle now.
    pub stored_minutes: u32,
}

/// The day the whole pool shares.
#[derive(Clone, Debug)]
pub struct DayFacts {
    /// The judged session.
    pub session: Session,
    /// [`open_market_minutes`].
    pub open: Option<MinuteSet>,
    /// The down-times.
    pub down: DownTimes,
    /// Every read worked and the day's candles were all saved.
    pub complete: bool,
}

/// One instrument's day, judged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DayMark {
    pub grade: Grade,
    /// Bits of [`reason`].
    pub reasons: u32,
    /// First IST second of the day on a socket.
    pub subscribed_from: Option<u32>,
    pub minutes_expected: u32,
    pub minutes_with_ticks: u32,
    pub minutes_lost: u32,
    pub hole_secs: u32,
    pub longest_hole_secs: u32,
    pub holes: Vec<Hole>,
}

/// When a copy was really arriving: its stays less its sockets' down-times.
/// The flag says a stay's socket is not known; that stay reads as arriving.
fn arriving(stays: &[SocketStay], down: &DownTimes) -> (Vec<Span>, bool) {
    let mut out = Vec::new();
    let mut unknown = false;
    for stay in stays {
        match stay.slot {
            Some(slot) => out.extend(subtract(&[stay.span], down.slot(slot))),
            None => {
                unknown = true;
                out.push(stay.span);
            }
        }
    }
    (subtract(&tidy(out), &down.process), unknown)
}

/// The live-blind stretches from `from` to the close, each with its cause.
fn blind_holes(facts: &DayFacts, stays: &ContractStays, from: u32) -> (Vec<Hole>, bool) {
    let down = &facts.down;
    let (primary, primary_unknown) = arriving(&stays.primary, down);
    // A backup whose socket is not known covers nothing: it is never taken as
    // proof that the instrument was still arriving.
    let known_backup: Vec<SocketStay> = stays
        .backup
        .iter()
        .copied()
        .filter(|s| s.slot.is_some())
        .collect();
    let (backup, _) = arriving(&known_backup, down);
    let live = tidy(primary.into_iter().chain(backup).collect());
    let blind = subtract(&[(from, facts.session.close())], &live);
    let mut holes = Vec::new();
    let mut push = |spans: Vec<Span>, source, slot| {
        holes.extend(spans.into_iter().map(|span| Hole {
            span,
            source,
            slot,
            stored_minutes: 0,
        }));
    };
    push(
        intersect(&blind, &down.process),
        HoleSource::ProcessDown,
        None,
    );
    let mut rest = subtract(&blind, &down.process);
    for stay in &stays.primary {
        let Some(slot) = stay.slot else { continue };
        let here = intersect(&intersect(&rest, &[stay.span]), down.slot(slot));
        rest = subtract(&rest, &here);
        push(here, HoleSource::SocketGap, Some(slot));
    }
    push(rest, HoleSource::NotSubscribed, None);
    (holes, primary_unknown)
}

/// Whole empty minutes between two busy ones (module header). `expected` is in
/// time order. A stretch that touches a blind second is left to the blind list.
fn silence_holes(
    session: Session,
    expected: &[usize],
    day: &CandleDay,
    blind: &[Span],
) -> Vec<Hole> {
    let mut holes = Vec::new();
    let mut last_traded: Option<usize> = None;
    for (at, &minute) in expected.iter().enumerate() {
        if !day.traded.contains(minute) {
            continue;
        }
        if let Some(before) = last_traded
            && at > before + 1
            // A stretch the market itself was shut in is not judged.
            && minute - expected[before] == at - before
            && day.busy.contains(expected[before])
            && day.busy.contains(minute)
        {
            let span = (
                session.minute_span(expected[before]).1,
                session.minute_span(minute).0,
            );
            if intersect(&[span], blind).is_empty() {
                holes.push(Hole {
                    span,
                    source: HoleSource::Silence,
                    slot: None,
                    stored_minutes: 0,
                });
            }
        }
        last_traded = Some(at);
    }
    holes
}

/// Judges one instrument's day. `stays` is `None` when nothing records it being
/// put on a socket. Pure, O(minutes × its own holes).
#[must_use]
pub fn mark_day(facts: &DayFacts, stays: Option<&ContractStays>, day: &CandleDay) -> DayMark {
    let session = facts.session;
    let first = stays
        .and_then(|s| s.primary.iter().map(|p| p.span.0).min())
        .filter(|first| *first < session.close());
    let mut reasons = 0;
    if !facts.complete {
        reasons |= reason::INPUTS_INCOMPLETE;
    }
    let (Some(stays), Some(first), Some(open)) = (stays, first, facts.open.as_ref()) else {
        if first.is_none() {
            reasons |= reason::NO_SUBSCRIBE_RECORD;
        }
        if facts.open.is_none() {
            reasons |= reason::MARKET_UNKNOWN;
        }
        return DayMark {
            grade: Grade::Unknown,
            reasons,
            subscribed_from: first,
            minutes_expected: 0,
            minutes_with_ticks: day.traded.count(),
            minutes_lost: 0,
            hole_secs: 0,
            longest_hole_secs: 0,
            holes: Vec::new(),
        };
    };
    let late = first > session.open();
    if late {
        reasons |= reason::LATE_SUBSCRIBED;
    }
    let from = first.max(session.open());
    // The part of the session before `from` in which the app was not up.
    let not_up: Option<Span> = facts
        .down
        .process
        .iter()
        .find(|down| down.0 <= session.open() && down.1 > session.open())
        .map(|down| (session.open(), down.1.min(from)))
        .filter(|span| span.0 < span.1);
    let expected: Vec<usize> = (0..session.minutes())
        .filter(|m| {
            let (start, end) = session.minute_span(*m);
            open.contains(*m) && (start >= from || not_up.is_some_and(|down| end <= down.1))
        })
        .collect();

    let (mut holes, slot_unknown) = blind_holes(facts, stays, from);
    holes.extend(not_up.map(|span| Hole {
        span,
        source: HoleSource::ProcessDown,
        slot: None,
        stored_minutes: 0,
    }));
    if slot_unknown {
        reasons |= reason::SOCKET_UNKNOWN;
    }
    let blind = tidy(holes.iter().map(|h| h.span).collect());
    let minutes_expected = u32::try_from(expected.len()).unwrap_or(u32::MAX);
    let traded = expected.iter().filter(|m| day.traded.contains(**m)).count();
    let traded = u32::try_from(traded).unwrap_or(u32::MAX);
    let thin = traded.saturating_mul(2) < minutes_expected;
    if !thin {
        holes.extend(silence_holes(session, &expected, day, &blind));
    }
    let all = tidy(holes.iter().map(|h| h.span).collect());

    let whole_minute_in = |spans: &[Span], minute: usize| {
        let (start, end) = session.minute_span(minute);
        spans.iter().any(|s| s.0 <= start && s.1 >= end)
    };
    for hole in &mut holes {
        reasons |= hole.source.reason();
        let inside = expected
            .iter()
            .filter(|m| day.traded.contains(**m) && whole_minute_in(&[hole.span], **m))
            .count();
        hole.stored_minutes = u32::try_from(inside).unwrap_or(u32::MAX);
    }
    holes.sort_unstable_by_key(|h| h.span);

    let (mut lost, mut not_judged) = (0_u32, 0_u32);
    for &minute in &expected {
        if whole_minute_in(&all, minute) {
            lost += 1;
        } else if !day.traded.contains(minute) {
            not_judged += 1;
        }
    }
    if thin {
        reasons |= reason::THIN;
    }
    if not_judged > 0 {
        reasons |= reason::EMPTY_NOT_JUDGED;
    }
    if day.traded.count() == 0 {
        reasons |= reason::NEVER_TRADED;
    }
    let grade = if lost > 0 {
        Grade::Bad
    } else if !facts.complete || slot_unknown || thin || minutes_expected == 0 {
        Grade::Unknown
    } else if holes.is_empty() && not_judged == 0 && !late {
        Grade::Ok
    } else {
        Grade::Usable
    };
    DayMark {
        grade,
        reasons,
        subscribed_from: Some(first),
        minutes_expected,
        minutes_with_ticks: traded,
        minutes_lost: lost,
        hole_secs: covered_secs(&all),
        longest_hole_secs: all.iter().map(|s| s.1 - s.0).max().unwrap_or(0),
        holes,
    }
}

#[cfg(test)]
#[path = "grade_tests.rs"]
mod tests;
