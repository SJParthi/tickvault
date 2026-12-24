//! The evening mark's reads and rows, without the reading and writing: the
//! SQL, the parsing, and turning one day's inputs into table rows. Pure.

use std::collections::{BTreeSet, HashMap};

use serde::Deserialize;
use tickvault_common::constants::EXCHANGE_SEGMENT_IDX_I;
use tickvault_common::feed::Feed;
use tickvault_common::segment::{segment_code_to_str, segment_str_to_code};
use tickvault_storage::candle_contract_labels::CandleContractLabels;
use tickvault_storage::contract_quality_persistence::{
    CONTRACT_QUALITY_DAILY_TABLE, ContractHoleRow, ContractQualityRow,
};
use tickvault_storage::feed_gap_audit_persistence::FEED_GAP_AUDIT_TABLE;
use tickvault_trading::candles::tf_index::TfIndex;

use super::ContractKey;
use super::gate::{Marks, StoredMark};
use super::grade::{
    CandleDay, DayFacts, DownTimes, Grade, MinuteSet, Session, mark_day, open_market_minutes,
};
use super::socket_log::SocketDay;
use super::spans::Span;

const NANOS_PER_SEC: i64 = 1_000_000_000;
const NANOS_PER_MICRO: i64 = 1_000;
const MICROS_PER_SEC: i64 = 1_000_000;
const SECS_PER_DAY: i64 = 86_400;

/// Minutes one candle read covers.
pub const CANDLE_READ_MINUTES: usize = 5;

/// Most rows one candle read returns: every instrument the feed may carry, in
/// each of its minutes. One more row than this means the read was cut.
pub const MAX_CANDLE_ROWS: usize = 25_000 * CANDLE_READ_MINUTES;

/// Most down-time rows of one day.
pub const MAX_GAP_ROWS: usize = 10_000;

/// Most marks of one day.
pub const MAX_MARK_ROWS: usize = 50_000;

/// Most hole rows written for one day.
pub const MAX_HOLE_ROWS: usize = 200_000;

/// How far back a down-time that reaches into the day may have begun.
const GAP_LOOK_BACK_DAYS: i64 = 7;

/// Reads the 1-minute candles of minutes `[from, to)` of the session. Pure.
#[must_use]
pub fn candles_sql(day_start_ist_nanos: i64, session: Session, from: usize, to: usize) -> String {
    let at = |minute: usize| {
        day_start_ist_nanos / NANOS_PER_MICRO
            + i64::from(session.minute_span(minute).0) * MICROS_PER_SEC
    };
    format!(
        "SELECT security_id, segment, (ts / 1) AS ts_us, volume, tick_count FROM {} \
         WHERE ts >= {} AND ts < {} AND feed = '{}' LIMIT {}",
        TfIndex::M1.table_name(),
        at(from),
        at(to),
        Feed::Dhan.as_str(),
        MAX_CANDLE_ROWS + 1
    )
}

/// Reads the main feed's down-times that touch the day. Pure.
#[must_use]
pub fn gaps_sql(day_start_ist_nanos: i64) -> String {
    let start = day_start_ist_nanos / NANOS_PER_MICRO;
    let day = SECS_PER_DAY * MICROS_PER_SEC;
    format!(
        "SELECT (ts / 1) AS ts_us, (gap_end / 1) AS end_us, connection_index \
         FROM {FEED_GAP_AUDIT_TABLE} WHERE ts >= {} AND ts < {} AND gap_end > {start} \
         AND feed = '{}' AND ws_type = 'main_feed' LIMIT {}",
        start - GAP_LOOK_BACK_DAYS * day,
        start + day,
        Feed::Dhan.as_str(),
        MAX_GAP_ROWS + 1
    )
}

/// Reads the stored marks of one day. Pure.
#[must_use]
pub fn marks_sql(day_start_ist_nanos: i64) -> String {
    let start = day_start_ist_nanos / NANOS_PER_MICRO;
    format!(
        "SELECT security_id, segment, contract, grade FROM {CONTRACT_QUALITY_DAILY_TABLE} \
         WHERE ts >= {start} AND ts < {} AND feed = '{}' LIMIT {}",
        start + SECS_PER_DAY * MICROS_PER_SEC,
        Feed::Dhan.as_str(),
        MAX_MARK_ROWS + 1
    )
}

/// QuestDB's `/exec` answer, typed.
#[derive(Deserialize)]
struct Answer<T> {
    dataset: Vec<T>,
}

/// The rows of one answer. More than `max` is an error: the read was cut, and
/// a cut read would look like missing data.
///
/// # Errors
/// The body is not the expected shape, or holds more than `max` rows.
pub fn parse_rows<T: serde::de::DeserializeOwned>(
    body: &str,
    max: usize,
) -> Result<Vec<T>, String> {
    let answer: Answer<T> = serde_json::from_str(body).map_err(|e| format!("answer: {e}"))?;
    if answer.dataset.len() > max {
        return Err(format!("the read was cut at {max} rows"));
    }
    Ok(answer.dataset)
}

/// `(security_id, segment, minute start in IST micros, volume, tick_count)`.
pub type CandleCells = (i64, String, i64, Option<i64>, Option<i64>);

/// `(start, end, connection_index)`, times in IST micros.
pub type GapCells = (i64, i64, i64);

/// `(security_id, segment, contract, grade)`.
pub type MarkCells = (i64, String, Option<String>, String);

/// The day's candles, per instrument.
#[derive(Clone, Debug, Default)]
pub struct CandleDays {
    /// Per instrument.
    pub by_key: HashMap<ContractKey, CandleDay>,
    /// Rows whose id, segment or minute cannot be read.
    pub unreadable: u32,
}

fn key_of(security_id: i64, segment: &str) -> Option<ContractKey> {
    Some((
        u64::try_from(security_id).ok()?,
        segment_str_to_code(segment)?,
    ))
}

impl CandleDays {
    /// Adds one read. O(rows).
    pub fn add(&mut self, day_start_ist_nanos: i64, session: Session, rows: &[CandleCells]) {
        let start = day_start_ist_nanos / NANOS_PER_MICRO;
        for (id, segment, ts_us, volume, ticks) in rows {
            let secs = ts_us.saturating_sub(start).div_euclid(MICROS_PER_SEC);
            let (Some(key), Some(minute)) = (key_of(*id, segment), session.minute_of(secs)) else {
                self.unreadable = self.unreadable.saturating_add(1);
                continue;
            };
            self.by_key.entry(key).or_default().add(
                minute,
                volume.unwrap_or(0),
                ticks.unwrap_or(0),
            );
        }
    }

    /// Minutes in which at least one index has a candle.
    #[must_use]
    pub fn index_minutes(&self, session: Session) -> MinuteSet {
        let mut out = MinuteSet::default();
        for (key, day) in &self.by_key {
            if key.1 == EXCHANGE_SEGMENT_IDX_I {
                (0..session.minutes())
                    .filter(|m| day.traded.contains(*m))
                    .for_each(|m| out.insert(m));
            }
        }
        out
    }
}

/// The table's down-times as whole seconds inside the day: a gap's first and
/// last part-seconds are not claimed. A negative connection is the whole app.
#[must_use]
pub fn day_gaps(day_start_ist_nanos: i64, rows: &[GapCells]) -> Vec<(Option<u8>, Span)> {
    let start = day_start_ist_nanos / NANOS_PER_MICRO;
    rows.iter()
        .filter_map(|(from, to, connection)| {
            let in_day = |us: i64| {
                us.saturating_sub(start)
                    .clamp(0, SECS_PER_DAY * MICROS_PER_SEC)
            };
            let from = in_day(*from).saturating_add(MICROS_PER_SEC - 1) / MICROS_PER_SEC;
            let to = in_day(*to) / MICROS_PER_SEC;
            let slot = if *connection < 0 {
                None
            } else {
                Some(u8::try_from(*connection).ok()?)
            };
            let span = (u32::try_from(from).ok()?, u32::try_from(to).ok()?);
            (span.0 < span.1).then_some((slot, span))
        })
        .collect()
}

/// Everything one day is judged from.
#[derive(Clone, Copy)]
pub struct DayInputs<'a> {
    /// IST midnight of the day.
    pub day_start_ist_nanos: i64,
    /// The judged session.
    pub session: Session,
    /// The stored candles.
    pub candles: &'a CandleDays,
    /// The stored down-times.
    pub gaps: &'a [GapCells],
    /// Which socket each instrument was on, `None` when no record was kept.
    pub sockets: Option<&'a SocketDay>,
    /// Longest quiet stretch the live detector saw, today only.
    pub quiet: &'a HashMap<ContractKey, u32>,
    /// Instrument names.
    pub labels: &'a CandleContractLabels,
    /// When this is written.
    pub graded_at_ist_nanos: i64,
}

/// One day's rows.
#[derive(Clone, Debug, Default)]
pub struct DayRows {
    /// One mark per instrument.
    pub marks: Vec<ContractQualityRow>,
    /// The blind stretches, at most [`MAX_HOLE_ROWS`].
    pub holes: Vec<ContractHoleRow>,
    /// Blind stretches past the cap: counted in their marks, not written.
    pub holes_left_out: usize,
    /// Instruments marked OK, USABLE, BAD and UNKNOWN.
    pub counts: [usize; 4],
    /// The instruments marked BAD, in key order.
    pub bad: Vec<ContractKey>,
}

/// Judges every instrument that was on a socket or has a candle. An instrument
/// is written even when nothing is known about it. O(instruments × minutes),
/// once a day.
#[must_use]
pub fn build_day(inputs: DayInputs<'_>) -> DayRows {
    let DayInputs {
        day_start_ist_nanos,
        session,
        candles,
        gaps,
        sockets,
        quiet,
        labels,
        graded_at_ist_nanos,
    } = inputs;
    let index_minutes = candles.index_minutes(session);
    let mut gaps = day_gaps(day_start_ist_nanos, gaps);
    let mut record_whole = sockets.is_some_and(|d| d.malformed == 0);
    if let Some(day) = sockets {
        gaps.extend(day.downs.iter().map(|(slot, span)| (Some(*slot), *span)));
        for silent in &day.app_silent {
            // An index candle in a stretch with no record says the app was
            // running and could not write the record: not known, not down.
            let heard = (0..session.minutes()).any(|m| {
                let (start, end) = session.minute_span(m);
                index_minutes.contains(m) && silent.0 <= start && end <= silent.1
            });
            if heard {
                record_whole = false;
            } else {
                gaps.push((None, *silent));
            }
        }
    }
    let down = DownTimes::new(&gaps);
    let facts = DayFacts {
        session,
        open: open_market_minutes(session, &index_minutes, &down),
        down,
        complete: candles.unreadable == 0 && record_whole,
    };
    let keys: BTreeSet<ContractKey> = sockets
        .into_iter()
        .flat_map(|d| d.contracts.keys())
        .chain(candles.by_key.keys())
        .copied()
        .collect();
    let mut out = DayRows::default();
    let at = |secs: u32| day_start_ist_nanos.saturating_add(i64::from(secs) * NANOS_PER_SEC);
    let none = CandleDay::default();
    for key in keys {
        let day = candles.by_key.get(&key).unwrap_or(&none);
        let mark = mark_day(&facts, sockets.and_then(|d| d.contracts.get(&key)), day);
        let security_id = i64::try_from(key.0).unwrap_or(i64::MAX);
        let segment = segment_code_to_str(key.1);
        let contract = labels
            .get(&(security_id, segment))
            .map(|name| name.to_string())
            .unwrap_or_default();
        out.counts[match mark.grade {
            Grade::Ok => 0,
            Grade::Usable => 1,
            Grade::Bad => 2,
            Grade::Unknown => 3,
        }] += 1;
        if mark.grade == Grade::Bad {
            out.bad.push(key);
        }
        for hole in &mark.holes {
            if out.holes.len() >= MAX_HOLE_ROWS {
                out.holes_left_out += 1;
                continue;
            }
            out.holes.push(ContractHoleRow {
                start_ist_nanos: at(hole.span.0),
                end_ist_nanos: at(hole.span.1),
                day_start_ist_nanos,
                feed: Feed::Dhan,
                security_id,
                segment,
                contract: contract.clone(),
                source: hole.source.as_str(),
                connection_index: hole.slot.map_or(-1, i64::from),
                live_blind: hole.source.live_blind(),
                stored_minutes: i64::from(hole.stored_minutes),
                graded_at_ist_nanos,
            });
        }
        out.marks.push(ContractQualityRow {
            day_start_ist_nanos,
            feed: Feed::Dhan,
            security_id,
            segment,
            contract,
            grade: mark.grade.as_str(),
            reason_bits: i64::from(mark.reasons),
            subscribed_from_secs: mark.subscribed_from.map_or(-1, i64::from),
            minutes_expected: i64::from(mark.minutes_expected),
            minutes_with_ticks: i64::from(mark.minutes_with_ticks),
            minutes_lost: i64::from(mark.minutes_lost),
            hole_count: i64::try_from(mark.holes.len()).unwrap_or(i64::MAX),
            hole_secs: i64::from(mark.hole_secs),
            longest_hole_secs: i64::from(mark.longest_hole_secs),
            live_longest_quiet_secs: quiet.get(&key).map_or(-1, |s| i64::from(*s)),
            day_ticks: day.ticks,
            day_volume: day.volume,
            settled: facts.complete,
            graded_at_ist_nanos,
        });
    }
    out
}

/// The stored marks as the gate's table for entries on `for_day`. A row whose
/// instrument cannot be read is left out, so that instrument stays unknown.
#[must_use]
pub fn marks_for_gate(for_day: i64, rows: &[MarkCells]) -> Marks {
    let mut marks = Marks {
        for_day,
        ..Marks::default()
    };
    for (id, segment, contract, grade) in rows {
        if let Some(key) = key_of(*id, segment) {
            let mark = StoredMark {
                grade: Grade::from_stored(grade),
                contract: contract.as_deref().unwrap_or_default().into(),
            };
            marks.by_key.insert(key, mark);
        }
    }
    marks
}

#[cfg(test)]
#[path = "report_tests.rs"]
mod tests;
